use anyhow::Result;
use crossterm::{
    cursor::Show as ShowCursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    layout::{Constraint, Direction, Layout, Rect},
    prelude::CrosstermBackend,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::backends::{Backend, FullHistory, all, by_name, full_history};
use crate::bookmarks;
use crate::nicknames;
use crate::session::{Role, Session};
use crate::util::{on_path, project_basename, relative_time, truncate};

const PAGE_JUMP: i32 = 10;
const PROJECT_COL_WIDTH: usize = 18;
const PREVIEW_LINE_WIDTH: usize = 120;
const PREVIEW_LINES_PER_TURN: usize = 8;
const AGX_MISSING_HINT: &str =
    " agx not on PATH — install from https://github.com/brevity1swos/agx";

/// Footer hint when the session's working directory is gone (project deleted
/// or moved). `v` and `o` both launch a process in that directory, and a
/// missing cwd makes the spawn fail with `NotFound`, which would otherwise
/// read as the tool being missing from PATH.
fn missing_cwd_hint(s: &Session) -> Option<String> {
    (!s.cwd.is_dir()).then(|| format!(" working directory {} no longer exists", s.cwd.display()))
}

fn dim<S: Into<std::borrow::Cow<'static, str>>>(s: S) -> Span<'static> {
    Span::styled(s, Style::default().fg(Color::DarkGray))
}

pub enum AppAction {
    Resume(Session),
    /// Start a NEW session in `target` seeded with the source conversation
    /// (the "open in `<tool>`" handoff).
    OpenIn {
        session: Session,
        target: &'static str,
    },
    View(Session),
    Quit,
}

enum Mode {
    List,
    Filter,
    Confirm {
        session: Session,
        pids: Vec<String>,
    },
    Help,
    NicknameInput {
        session_id: String,
        buf: String,
    },
    /// "Open in …" picker: carry the selected conversation into a different
    /// tool as a fresh, context-seeded session.
    OpenIn {
        session: Session,
        targets: Vec<&'static str>,
        sel: usize,
    },
}

/// Backend names a session could be handed off to — every registered
/// backend except the one that owns it.
fn openin_targets(backends: &[Box<dyn Backend>], own: &str) -> Vec<&'static str> {
    backends
        .iter()
        .map(|b| b.name())
        .filter(|n| *n != own)
        .collect()
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, ShowCursor);
    }
}

/// id → full-history searchable text + exact turn count, shared between the
/// TUI loop (reads) and the warm-up thread (writes).
type SearchCache = Arc<RwLock<HashMap<String, FullHistory>>>;

/// Read every session's full conversation into `cache`. Runs on a background
/// thread right after TUI startup so `/` searches full history — and the
/// preview's exact message count fills in — without slowing the tail-window
/// scan or blocking navigation; sessions the warm-up hasn't reached yet fall
/// back to their scan-time `searchable`. Unreadable files are not cached.
/// Warm-up reads whole files; don't fan that out to every core the way the
/// (cheap) tail-window scan does — a 64-core NFS login node would otherwise
/// issue 64 concurrent full-file reads for a background nicety.
const WARM_THREADS_MAX: usize = 8;

fn warm_search_cache(
    work: Vec<(String, &'static str, PathBuf)>,
    cache: &SearchCache,
    cancel: &AtomicBool,
) {
    let backends = all();
    let warm_one = |(id, backend_name, origin): (String, &'static str, PathBuf)| {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let Some(b) = by_name(&backends, backend_name) else {
            return;
        };
        if let Some(full) = full_history(b, &origin)
            && let Ok(mut map) = cache.write()
        {
            map.insert(id, full);
        }
    };
    match rayon::ThreadPoolBuilder::new()
        .num_threads(rayon::current_num_threads().min(WARM_THREADS_MAX))
        .build()
    {
        Ok(pool) => pool.install(|| work.into_par_iter().for_each(warm_one)),
        Err(_) => work.into_par_iter().for_each(warm_one),
    }
}

pub fn run(sessions: Vec<Session>, backends: &[Box<dyn Backend>]) -> Result<AppAction> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // No mouse capture: ccr never reads mouse events, and capturing them
    // disables the terminal's native click-drag text selection — being able
    // to select and copy text out of the picker matters more.
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let _guard = TerminalGuard;

    let mut state = ListState::default();
    if !sessions.is_empty() {
        state.select(Some(0));
    }
    let mut filter = String::new();
    let mut mode = Mode::List;
    let mut bookmarked: HashSet<String> = bookmarks::load();
    let mut nicknames: HashMap<String, String> = nicknames::load();
    // One-line feedback for transient actions (e.g. "yanked prompt via
    // pbcopy"), shown in the footer until the next key press.
    let mut status: Option<String> = None;

    let search_cache: SearchCache = Arc::new(RwLock::new(HashMap::new()));
    let warming = Arc::new(AtomicBool::new(true));
    let cancel_warm = Arc::new(AtomicBool::new(false));
    {
        let work: Vec<(String, &'static str, PathBuf)> = sessions
            .iter()
            .map(|s| (s.id.clone(), s.backend, s.origin.clone()))
            .collect();
        let cache = Arc::clone(&search_cache);
        let warming = Arc::clone(&warming);
        let cancel = Arc::clone(&cancel_warm);
        std::thread::spawn(move || {
            // Clear `warming` even if a worker panic unwinds out of rayon —
            // otherwise the UI would stay on the 250ms tick forever.
            struct ClearOnDrop(Arc<AtomicBool>);
            impl Drop for ClearOnDrop {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _clear = ClearOnDrop(warming);
            warm_search_cache(work, &cache, &cancel);
        });
    }

    let result = loop {
        // Snapshot BEFORE building `visible`: if the warm-up finishes after
        // this frame's cache read, the snapshot still gates one more tick, so
        // the next frame is built from the completed cache before the loop
        // returns to blocking reads.
        let was_warming = warming.load(Ordering::Acquire);
        // One read lock per frame; writers (warm-up threads) interleave
        // between frames.
        let cache = search_cache.read().ok();
        let warmed = |s: &Session| cache.as_ref().and_then(|m| m.get(&s.id));
        let visible: Vec<&Session> = sessions
            .iter()
            .filter(|s| {
                let full = warmed(s).map(|h| h.searchable.as_str());
                matches_filter(s, &filter, &nicknames, full)
            })
            .collect();
        match state.selected() {
            Some(sel) if sel >= visible.len() => state.select(if visible.is_empty() {
                None
            } else {
                Some(visible.len() - 1)
            }),
            None if !visible.is_empty() => state.select(Some(0)),
            _ => {}
        }

        let selected_count = state.selected().and_then(|i| visible.get(i)).map(|s| {
            count_label(
                s.message_count.or_else(|| warmed(s).map(|h| h.turns)),
                was_warming,
            )
        });
        drop(cache);

        terminal.draw(|f| {
            ui(
                f,
                &visible,
                &mut state,
                &filter,
                &mode,
                &bookmarked,
                &nicknames,
                selected_count.as_deref(),
                status.as_deref(),
                was_warming,
            )
        })?;

        // While the warm-up runs, tick every 250ms so `/` results repaint as
        // the cache fills; afterwards block on input as before.
        if was_warming && !event::poll(Duration::from_millis(250))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if is_interrupt(&key) {
            break AppAction::Quit;
        }
        // Status feedback lasts exactly one key press.
        status = None;

        match &mode {
            Mode::Filter => match key.code {
                KeyCode::Esc => {
                    mode = Mode::List;
                    filter.clear();
                }
                KeyCode::Enter => mode = Mode::List,
                KeyCode::Backspace => {
                    filter.pop();
                }
                KeyCode::Char(c) => filter.push(c),
                _ => {}
            },
            Mode::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('?') | KeyCode::F(1) | KeyCode::Char('q')
                ) {
                    mode = Mode::List;
                }
            }
            Mode::Confirm { session, .. } => match confirm_choice(key.code) {
                Some(true) => break AppAction::Resume(session.clone()),
                Some(false) => mode = Mode::List,
                None => {}
            },
            Mode::NicknameInput { session_id, buf } => {
                let id = session_id.clone();
                let mut next_buf = buf.clone();
                match key.code {
                    KeyCode::Esc => mode = Mode::List,
                    KeyCode::Enter => {
                        let _ = nicknames::set(&mut nicknames, &id, &next_buf);
                        mode = Mode::List;
                    }
                    KeyCode::Backspace => {
                        next_buf.pop();
                        mode = Mode::NicknameInput {
                            session_id: id,
                            buf: next_buf,
                        };
                    }
                    KeyCode::Char(c) => {
                        next_buf.push(c);
                        mode = Mode::NicknameInput {
                            session_id: id,
                            buf: next_buf,
                        };
                    }
                    _ => {}
                }
            }
            Mode::OpenIn {
                session,
                targets,
                sel,
            } => {
                let session = session.clone();
                let targets = targets.clone();
                let mut sel = *sel;
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left | KeyCode::Char('h') => {
                        mode = Mode::List;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        sel = sel.saturating_sub(1);
                        mode = Mode::OpenIn {
                            session,
                            targets,
                            sel,
                        };
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        sel = (sel + 1).min(targets.len().saturating_sub(1));
                        mode = Mode::OpenIn {
                            session,
                            targets,
                            sel,
                        };
                    }
                    KeyCode::Enter => {
                        if let Some(&target) = targets.get(sel) {
                            break AppAction::OpenIn { session, target };
                        }
                        mode = Mode::List;
                    }
                    _ => {
                        mode = Mode::OpenIn {
                            session,
                            targets,
                            sel,
                        };
                    }
                }
            }
            Mode::List => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break AppAction::Quit,
                KeyCode::Char('/') => {
                    // Focus the search bar, keeping any existing query so it
                    // can be refined; Esc clears it.
                    mode = Mode::Filter;
                }
                KeyCode::Char('?') | KeyCode::F(1) => mode = Mode::Help,
                KeyCode::Down | KeyCode::Char('j') => move_sel(&mut state, &visible, 1),
                KeyCode::Up | KeyCode::Char('k') => move_sel(&mut state, &visible, -1),
                KeyCode::PageDown => move_sel(&mut state, &visible, PAGE_JUMP),
                KeyCode::PageUp => move_sel(&mut state, &visible, -PAGE_JUMP),
                KeyCode::Home | KeyCode::Char('g') if !visible.is_empty() => {
                    state.select(Some(0));
                }
                KeyCode::End | KeyCode::Char('G') if !visible.is_empty() => {
                    state.select(Some(visible.len() - 1));
                }
                KeyCode::Char('b') | KeyCode::Char('B') => {
                    if let Some(sel) = state.selected()
                        && let Some(s) = visible.get(sel)
                    {
                        let _ = bookmarks::toggle(&mut bookmarked, &s.id);
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    if let Some(sel) = state.selected()
                        && let Some(s) = visible.get(sel)
                    {
                        let existing = nicknames.get(&s.id).cloned().unwrap_or_default();
                        mode = Mode::NicknameInput {
                            session_id: s.id.clone(),
                            buf: existing,
                        };
                    }
                }
                KeyCode::Char('v') | KeyCode::Char('V') => {
                    if let Some(sel) = state.selected()
                        && let Some(s) = visible.get(sel)
                    {
                        if let Some(msg) = missing_cwd_hint(s) {
                            status = Some(msg);
                        } else if on_path("agx") {
                            break AppAction::View((*s).clone());
                        } else {
                            status = Some(AGX_MISSING_HINT.into());
                        }
                    }
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if let Some(sel) = state.selected()
                        && let Some(s) = visible.get(sel)
                    {
                        // Yank the last user prompt (the title's source) —
                        // full text, not the 80-char truncated title.
                        let text = s
                            .preview
                            .iter()
                            .rev()
                            .find(|t| t.role == Role::User)
                            .map(|t| t.text.clone())
                            .unwrap_or_else(|| s.title.clone());
                        status = match crate::util::copy_to_clipboard(&text) {
                            Ok(helper) => Some(format!(
                                " yanked last prompt via {helper} ({} chars)",
                                text.chars().count()
                            )),
                            Err(e) => Some(format!(" yank failed: {e}")),
                        };
                    }
                }
                KeyCode::Char('o') | KeyCode::Char('O') | KeyCode::Right | KeyCode::Char('l') => {
                    if let Some(sel) = state.selected()
                        && let Some(s) = visible.get(sel)
                    {
                        let targets = openin_targets(backends, s.backend);
                        if let Some(msg) = missing_cwd_hint(s) {
                            status = Some(msg);
                        } else if targets.is_empty() {
                            status = Some(" no other tool to open this in".into());
                        } else {
                            mode = Mode::OpenIn {
                                session: (**s).clone(),
                                targets,
                                sel: 0,
                            };
                        }
                    }
                }
                KeyCode::Enter => {
                    if let Some(sel) = state.selected()
                        && let Some(s) = visible.get(sel)
                    {
                        let pids = by_name(backends, s.backend)
                            .map(|b| b.running(s))
                            .unwrap_or_default();
                        if pids.is_empty() {
                            break AppAction::Resume((*s).clone());
                        }
                        mode = Mode::Confirm {
                            session: (*s).clone(),
                            pids,
                        };
                    }
                }
                _ => {}
            },
        }
    };

    // Every exit path (quit, resume, view) stops the background warm-up —
    // the resumed child shouldn't inherit full-store reads (NFS especially).
    cancel_warm.store(true, Ordering::Release);
    Ok(result)
}

/// `full_text` is the warmed full-history searchable for this session when
/// available. It EXTENDS the scan-time tail-window `s.searchable` rather than
/// replacing it: for conversations longer than `SEARCHABLE_CAP` the full text
/// is capped from the start (oldest turns kept) while `s.searchable` holds the
/// newest turns — checking both keeps recent matches working on long sessions.
///
/// The query is space-separated keywords; EVERY keyword must match somewhere
/// (AND), each in any field — so `claude panic` finds claude sessions about a
/// panic, and `codex api retry` narrows codex sessions mentioning both terms.
fn matches_filter(
    s: &Session,
    filter: &str,
    nicknames: &HashMap<String, String>,
    full_text: Option<&str>,
) -> bool {
    let keywords: Vec<String> = filter
        .split_whitespace()
        .map(|k| k.to_lowercase())
        .collect();
    if keywords.is_empty() {
        return true;
    }
    let title = s.title.to_lowercase();
    let cwd = s.cwd.to_string_lossy().to_lowercase();
    let tool = s.backend.to_lowercase();
    let nick = nicknames.get(&s.id).map(|n| n.to_lowercase());
    keywords.iter().all(|k| {
        title.contains(k)
            || cwd.contains(k)
            || tool.contains(k)
            || s.searchable.contains(k)
            || full_text.is_some_and(|t| t.contains(k))
            || nick.as_deref().is_some_and(|n| n.contains(k))
    })
}

/// Ctrl+C. Raw mode delivers it as a key event rather than SIGINT, so without
/// this it would be ignored in the list and typed as `c` into text inputs.
fn is_interrupt(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
}

/// Live-session confirm modal: `Some(true)` resume anyway, `Some(false)`
/// cancel, `None` ignore. Only an explicit `y` confirms — Enter is the key that
/// opened the modal, so accepting it would let a double-tap skip the warning.
fn confirm_choice(code: KeyCode) -> Option<bool> {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') => Some(true),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(false),
        _ => None,
    }
}

fn move_sel(state: &mut ListState, visible: &[&Session], delta: i32) {
    if visible.is_empty() {
        return;
    }
    let cur = state.selected().unwrap_or(0) as i32;
    let new = (cur + delta).clamp(0, visible.len() as i32 - 1);
    state.select(Some(new as usize));
}

/// Preview's `msgs:` value. The exact count comes from the scan or, for
/// tail-window scans, from the background warm-up — never from a blocking
/// re-read on the UI thread. `…` while the warm-up may still fill it; `?`
/// once it has finished without one (unreadable file).
fn count_label(count: Option<usize>, warming: bool) -> String {
    match count {
        Some(n) => n.to_string(),
        None if warming => "…".into(),
        None => "?".into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn ui(
    f: &mut Frame,
    sessions: &[&Session],
    state: &mut ListState,
    filter: &str,
    mode: &Mode,
    bookmarked: &HashSet<String>,
    nicknames: &HashMap<String, String>,
    selected_count: Option<&str>,
    status: Option<&str>,
    indexing: bool,
) {
    let size = f.area();
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(size);

    let live = sessions.iter().filter(|s| s.possibly_live).count();
    let header = format!(
        " ccr — {} session{}  {}",
        sessions.len(),
        if sessions.len() == 1 { "" } else { "s" },
        if live > 0 {
            format!("({live} possibly live)")
        } else {
            String::new()
        },
    );
    f.render_widget(
        Paragraph::new(header).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        outer[0],
    );

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(outer[2]);

    render_search_bar(
        f,
        outer[1],
        filter,
        matches!(mode, Mode::Filter),
        sessions.len(),
        indexing,
    );
    render_list(f, columns[0], sessions, state, bookmarked, nicknames);
    render_preview(f, columns[1], sessions, state, nicknames, selected_count);

    let footer = if let Some(status) = status {
        Span::styled(format!(" {status} "), Style::default().fg(Color::Green))
    } else {
        match mode {
            Mode::Filter => Span::styled(
                " typing filters · Enter to apply · Esc to clear and exit ",
                Style::default().fg(Color::Yellow),
            ),
            Mode::Confirm { .. } => Span::styled(
                " confirm: y = resume anyway · n/Esc = cancel ",
                Style::default().fg(Color::Yellow),
            ),
            Mode::NicknameInput { .. } => Span::styled(
                " n: set nickname  (Enter save · Esc cancel · empty = remove) ",
                Style::default().fg(Color::Yellow),
            ),
            Mode::OpenIn { .. } => Span::styled(
                " open in: ↑/↓ choose · Enter open · Esc cancel ",
                Style::default().fg(Color::Yellow),
            ),
            Mode::Help => Span::styled(" ? / Esc to close ", Style::default().fg(Color::DarkGray)),
            Mode::List => Span::styled(
                " Enter resume · v view · o open in… · y yank prompt · b bookmark · n nickname · / search · ? help · q quit ",
                Style::default().fg(Color::DarkGray),
            ),
        }
    };
    f.render_widget(Paragraph::new(Line::from(footer)), outer[2]);

    match mode {
        Mode::Confirm { session, pids } => render_confirm(f, size, session, pids),
        Mode::Help => render_help(f, size),
        Mode::NicknameInput { session_id, buf } => render_nickname_input(f, size, session_id, buf),
        Mode::OpenIn {
            session,
            targets,
            sel,
        } => render_openin(f, size, session, targets, *sel),
        Mode::List | Mode::Filter => {}
    }
}

/// Always-visible query bar above the session list. Focused (via `/`) it
/// takes keystrokes and shows a cursor; unfocused it keeps showing the
/// active query so it's obvious why the list is filtered. Keywords are
/// space-separated; every one must match.
fn render_search_bar(
    f: &mut Frame,
    area: Rect,
    filter: &str,
    focused: bool,
    matches: usize,
    indexing: bool,
) {
    let bar_style = if focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let mut spans: Vec<Span> = vec![Span::styled(" / ", bar_style)];
    if focused {
        spans.push(Span::styled(
            format!("{filter}_"),
            Style::default().fg(Color::Yellow),
        ));
        spans.push(Span::styled(
            "   (Enter apply · Esc clear)",
            Style::default().fg(Color::DarkGray),
        ));
    } else if filter.is_empty() {
        spans.push(Span::styled(
            "search prompts, projects, tools, content — keywords are ANDed",
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        spans.push(Span::styled(
            filter.to_string(),
            Style::default().fg(Color::White),
        ));
        spans.push(Span::styled(
            format!(
                "   {matches} match{} ",
                if matches == 1 { "" } else { "es" }
            ),
            Style::default().fg(Color::Cyan),
        ));
    }
    // While the background full-history warm-up is still running, content
    // matches may be incomplete — say so instead of looking broken.
    if indexing && !filter.is_empty() {
        spans.push(Span::styled(
            " · indexing full history…",
            Style::default().fg(Color::DarkGray),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_list(
    f: &mut Frame,
    area: Rect,
    sessions: &[&Session],
    state: &mut ListState,
    bookmarked: &HashSet<String>,
    nicknames: &HashMap<String, String>,
) {
    let items: Vec<ListItem> = sessions
        .iter()
        .map(|s| {
            let project = project_basename(&s.cwd);
            let rel = relative_time(s.last_activity);
            let mut spans = vec![Span::styled(
                if bookmarked.contains(&s.id) {
                    "★ "
                } else {
                    "  "
                },
                Style::default().fg(Color::Yellow),
            )];
            spans.extend([
                Span::styled(
                    format!("[{}] ", s.backend),
                    Style::default().fg(Color::Magenta),
                ),
                Span::styled(
                    format!(
                        "{:<w$}",
                        truncate(&project, PROJECT_COL_WIDTH),
                        w = PROJECT_COL_WIDTH
                    ),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {rel}"), Style::default().fg(Color::DarkGray)),
            ]);
            if s.possibly_live {
                spans.push(Span::styled(
                    "  ● live",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            // Nicknamed rows are 3 lines: tags, yellow nickname, then the
            // auto-derived last-message title (dim) for context.
            // Unnicknamed rows are 2 lines: tags + title (white).
            let mut lines = vec![Line::from(spans)];
            if let Some(nick) = nicknames.get(&s.id) {
                lines.push(Line::from(Span::styled(
                    format!("  {nick}"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(Span::styled(
                    format!("  {}", s.title),
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    format!("  {}", s.title),
                    Style::default().fg(Color::White),
                )));
            }
            ListItem::new(lines)
        })
        .collect();

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(" Sessions "))
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    f.render_stateful_widget(list, area, state);
}

fn render_preview(
    f: &mut Frame,
    area: Rect,
    sessions: &[&Session],
    state: &ListState,
    nicknames: &HashMap<String, String>,
    selected_count: Option<&str>,
) {
    let block = Block::default().borders(Borders::ALL).title(" Preview ");
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(sel) = state.selected() else { return };
    let Some(s) = sessions.get(sel) else { return };

    let mut lines: Vec<Line> = Vec::new();

    if let Some(nick) = nicknames.get(&s.id) {
        lines.push(Line::from(vec![
            dim("nick:   "),
            Span::styled(
                nick.clone(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    lines.extend([
        Line::from(vec![
            dim("tool:   "),
            Span::styled(s.backend, Style::default().fg(Color::Magenta)),
        ]),
        Line::from(vec![
            dim("cwd:    "),
            Span::styled(
                s.cwd.display().to_string(),
                Style::default().fg(Color::Green),
            ),
        ]),
        Line::from(vec![
            dim("last:   "),
            Span::raw(format!(
                "{}  ({})",
                s.last_activity.format("%Y-%m-%d %H:%M"),
                relative_time(s.last_activity)
            )),
        ]),
        Line::from(vec![
            dim("msgs:   "),
            Span::raw(selected_count.unwrap_or("…").to_string()),
        ]),
        Line::from(vec![dim("id:     "), Span::raw(s.id.clone())]),
    ]);

    if s.possibly_live {
        lines.push(Line::from(Span::styled(
            "status: ● recently active — may be running",
            Style::default().fg(Color::Yellow),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(dim("── recent turns ──")));

    for t in &s.preview {
        let (tag, color) = match t.role {
            Role::User => ("❯ user", Color::Cyan),
            Role::Assistant => ("◆ asst", Color::Magenta),
        };
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            tag,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
        for raw in t.text.lines().take(PREVIEW_LINES_PER_TURN) {
            lines.push(Line::from(Span::raw(truncate(raw, PREVIEW_LINE_WIDTH))));
        }
    }

    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

fn render_confirm(f: &mut Frame, area: Rect, session: &Session, pids: &[String]) {
    let area = centered(area, 80, (pids.len() as u16 + 11).min(20));
    f.render_widget(Clear, area);

    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            "⚠  Session may already be running",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(vec![dim("tool:    "), Span::raw(session.backend)]),
        Line::from(vec![dim("session: "), Span::raw(&session.id)]),
        Line::from(vec![
            dim("cwd:     "),
            Span::raw(session.cwd.display().to_string()),
        ]),
        Line::from(""),
        Line::from(dim("matching processes:")),
    ];
    for p in pids {
        lines.push(Line::from(Span::raw(truncate(p, 76))));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Resuming may interleave writes and corrupt the session.",
        Style::default().fg(Color::Red),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            "[y]",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" resume anyway    "),
        Span::styled(
            "[n]",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" cancel"),
    ]));

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Confirm resume ")
        .border_style(Style::default().fg(Color::Yellow));
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// "Open in …" picker: hand the selected conversation to a different tool.
/// The target starts a NEW session seeded with the transcript as its first
/// prompt — no reattach, so no live-check is needed.
fn render_openin(
    f: &mut Frame,
    area: Rect,
    session: &Session,
    targets: &[&'static str],
    sel: usize,
) {
    let area = centered(area, 64, (targets.len() as u16 + 8).min(20));
    f.render_widget(Clear, area);

    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            "Open this conversation in…",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(vec![
            dim("  from: "),
            Span::raw(format!(
                "[{}] {}",
                session.backend,
                truncate(&session.title, 40)
            )),
        ]),
        Line::from(""),
    ];

    for (i, t) in targets.iter().enumerate() {
        let marker = if i == sel { "▶ " } else { "  " };
        let style = if i == sel {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(Span::styled(format!("{marker}{t}"), style)));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(dim(
        "starts a NEW session there, seeded with the transcript",
    )));

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Open in… ")
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_nickname_input(f: &mut Frame, area: Rect, session_id: &str, buf: &str) {
    let area = centered(area, 62, 8);
    f.render_widget(Clear, area);
    let lines = vec![
        Line::from(Span::styled(
            "Set session nickname:",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(vec![
            dim("  id:    "),
            Span::styled(
                truncate(session_id, 44),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            dim("  name:  "),
            Span::styled(
                format!("{buf}_"),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Enter save · Esc cancel · (empty = remove nickname)",
            Style::default().fg(Color::DarkGray),
        )),
    ];
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Nickname ")
        .border_style(Style::default().fg(Color::Yellow));
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_help(f: &mut Frame, area: Rect) {
    let area = centered(area, 70, 27);
    f.render_widget(Clear, area);

    let k = |key: &'static str, desc: &'static str| -> Line<'static> {
        Line::from(vec![
            Span::styled(
                format!("  {key:<12}"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(desc),
        ])
    };
    let section = |name: &'static str| -> Line<'static> {
        Line::from(Span::styled(
            name,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    };

    let lines = vec![
        section("Navigation"),
        k("↑ / k", "up"),
        k("↓ / j", "down"),
        k("g / Home", "jump to top"),
        k("G / End", "jump to bottom"),
        k("PgUp / PgDn", "page up / down (10 rows)"),
        Line::from(""),
        section("Actions"),
        k("Enter", "resume selected session (with live-check)"),
        k(
            "o / →",
            "open in… — continue this conversation in another tool",
        ),
        k("y", "yank last user prompt to the system clipboard"),
        k("v", "view session turns in agx (requires `agx` on PATH)"),
        k(
            "b",
            "toggle bookmark (★ marker, persists in ~/.ccr/bookmarks.json)",
        ),
        k("n", "set nickname — yellow label above the last message"),
        k(
            "/",
            "search — space-separated keywords, all must match; any field",
        ),
        k("? / F1", "this help"),
        k("q / Esc / ^C", "quit"),
        Line::from(""),
        section("Indicators"),
        k("[tool]", "which CLI assistant owns the session"),
        k("● live", "modified < 5 min ago — may be running"),
        Line::from(""),
        Line::from(Span::styled(
            "Text is plain terminal output: select and copy",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            "with your terminal's native selection. `open in…`",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            "starts a fresh session seeded with the transcript.",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Help — ccr ")
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;
    use std::path::PathBuf;

    fn sess(title: &str, cwd: &str, backend: &'static str) -> Session {
        Session {
            backend,
            id: "x".into(),
            cwd: PathBuf::from(cwd),
            title: title.into(),
            last_activity: Local::now(),
            message_count: Some(0),
            preview: Vec::new(),
            possibly_live: false,
            origin: PathBuf::from("<test>"),
            searchable: String::new(),
        }
    }

    fn no_nicknames() -> HashMap<String, String> {
        HashMap::new()
    }

    #[test]
    fn missing_cwd_hint_only_for_absent_dirs() {
        let here = std::env::temp_dir();
        assert_eq!(
            missing_cwd_hint(&sess("t", here.to_str().unwrap(), "claude")),
            None
        );
        let gone = here.join("ccr-test-no-such-dir-7f3a");
        let hint = missing_cwd_hint(&sess("t", gone.to_str().unwrap(), "claude"))
            .expect("hint for a missing cwd");
        assert!(hint.contains("no longer exists") && hint.contains("ccr-test-no-such-dir-7f3a"));
    }

    #[test]
    fn openin_targets_excludes_owning_backend() {
        let backends = crate::backends::all();
        let names: Vec<&str> = backends.iter().map(|b| b.name()).collect();
        assert!(names.len() >= 2, "test assumes several registered backends");
        for own in &names {
            let targets = openin_targets(&backends, own);
            assert!(!targets.is_empty());
            assert!(!targets.contains(own));
            for other in &names {
                if other != own {
                    assert!(targets.contains(other), "{other} missing for own={own}");
                }
            }
        }
    }

    #[test]
    fn empty_filter_matches_everything() {
        assert!(matches_filter(
            &sess("hello", "/x", "claude"),
            "",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn whitespace_only_query_matches_everything() {
        assert!(matches_filter(
            &sess("hello", "/x", "claude"),
            "   ",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn multi_keyword_requires_every_keyword() {
        let s = sess("panic hotfix", "/proj", "claude");
        assert!(matches_filter(&s, "panic hotfix", &no_nicknames(), None));
        assert!(matches_filter(&s, "hotfix panic", &no_nicknames(), None));
        assert!(!matches_filter(
            &s,
            "panic regression",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn multi_keyword_matches_across_different_fields() {
        // "claude" lives in the tool tag, "proj" in the cwd — both must hit.
        let s = sess("unrelated title", "/home/me/proj", "claude");
        assert!(matches_filter(&s, "claude proj", &no_nicknames(), None));
        assert!(!matches_filter(&s, "codex proj", &no_nicknames(), None));
    }

    #[test]
    fn keyword_can_match_via_full_history() {
        let mut s = sess("t", "/x", "gemini");
        s.searchable = "filler\nearlyneedle77 from turn one\nmore".into();
        assert!(matches_filter(
            &s,
            "gemini earlyneedle77",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn keyword_can_match_via_nickname() {
        let mut nicks = no_nicknames();
        nicks.insert("x".into(), "submission prep".into());
        let s = sess("some title", "/x", "claude");
        assert!(matches_filter(&s, "submission", &nicks, None));
        assert!(matches_filter(&s, "claude submission", &nicks, None));
        assert!(!matches_filter(&s, "submission codex", &nicks, None));
    }

    #[test]
    fn filter_matches_title_case_insensitive() {
        assert!(matches_filter(
            &sess("Hello World", "/x", "claude"),
            "HELLO",
            &no_nicknames(),
            None
        ));
        assert!(matches_filter(
            &sess("hello world", "/x", "claude"),
            "Hello",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn filter_matches_cwd() {
        assert!(matches_filter(
            &sess("x", "/home/me/proj", "claude"),
            "proj",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn filter_matches_backend_tag() {
        assert!(matches_filter(
            &sess("x", "/y", "claude"),
            "claud",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn filter_rejects_no_match() {
        assert!(!matches_filter(
            &sess("hello", "/y", "claude"),
            "xyz",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn full_text_extends_recent_searchable() {
        let mut s = sess("title", "/x", "claude");
        s.searchable = "recent turns only".into();
        // Needle lives only in the warmed full history.
        assert!(!matches_filter(&s, "ancient", &no_nicknames(), None));
        assert!(matches_filter(
            &s,
            "ancient",
            &no_nicknames(),
            Some("an ancient needle from turn one")
        ));
        // The tail-window text still matches WITH a cache entry present — on
        // >cap conversations the full text is oldest-turns-only, so recent
        // matches must keep coming from s.searchable.
        assert!(matches_filter(
            &s,
            "recent",
            &no_nicknames(),
            Some("an ancient needle from turn one")
        ));
        // And with no cache entry at all.
        assert!(matches_filter(&s, "recent", &no_nicknames(), None));
    }

    #[test]
    fn warm_search_cache_fills_from_session_files() {
        use std::io::Write;
        let mut path = std::env::temp_dir();
        path.push(format!("ccr-warm-cache-{}.jsonl", std::process::id()));
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"user","cwd":"/p","timestamp":"2026-04-19T10:00:00Z","message":{{"content":"WarmNeedle in history"}}}}"#
        )
        .unwrap();
        drop(f);
        let cache: SearchCache = Arc::new(RwLock::new(HashMap::new()));
        let cancel = AtomicBool::new(false);
        warm_search_cache(
            vec![("sess-1".into(), "claude", path.clone())],
            &cache,
            &cancel,
        );
        let map = cache.read().unwrap();
        // Lowercased by append_searchable, keyed by session id, with the
        // exact turn count alongside.
        let warmed = map.get("sess-1").unwrap();
        assert!(warmed.searchable.contains("warmneedle in history"));
        assert_eq!(warmed.turns, 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn warm_search_cache_skips_unreadable_and_cancelled() {
        let cache: SearchCache = Arc::new(RwLock::new(HashMap::new()));
        // Unreadable file → NOT cached (tail fallback keeps working for that
        // session; its count shows as unknown).
        warm_search_cache(
            vec![("gone".into(), "claude", PathBuf::from("/no/such/file"))],
            &cache,
            &AtomicBool::new(false),
        );
        assert!(cache.read().unwrap().is_empty());
        // Cancelled before start → nothing is read or cached.
        let mut real = std::env::temp_dir();
        real.push(format!("ccr-warm-cancel-{}.jsonl", std::process::id()));
        std::fs::write(&real, "{}").ok();
        warm_search_cache(
            vec![("c1".into(), "claude", real.clone())],
            &cache,
            &AtomicBool::new(true),
        );
        assert!(cache.read().unwrap().is_empty());
        std::fs::remove_file(&real).ok();
    }

    #[test]
    fn filter_matches_full_turn_content() {
        let mut s = sess("unrelated title", "/x", "claude");
        s.searchable = "the panic came from a race on ccr_trash_dir".into();
        assert!(matches_filter(&s, "race", &no_nicknames(), None));
        assert!(matches_filter(&s, "CCR_TRASH_DIR", &no_nicknames(), None));
        assert!(!matches_filter(
            &s,
            "nonexistentword",
            &no_nicknames(),
            None
        ));
    }

    #[test]
    fn filter_matches_nickname() {
        let s = sess("last user message", "/x", "claude");
        let mut nicks = HashMap::new();
        nicks.insert("x".into(), "auth refactor sprint".into());
        assert!(matches_filter(&s, "auth", &nicks, None));
        assert!(matches_filter(&s, "SPRINT", &nicks, None)); // case-insensitive
        assert!(!matches_filter(&s, "xyz", &nicks, None));
    }

    #[test]
    fn move_sel_clamps_to_bounds() {
        let mut state = ListState::default();
        let s = sess("x", "/y", "claude");
        let refs: Vec<&Session> = vec![&s, &s, &s];
        move_sel(&mut state, &refs, 2);
        assert_eq!(state.selected(), Some(2));
        move_sel(&mut state, &refs, 5);
        assert_eq!(state.selected(), Some(2));
        move_sel(&mut state, &refs, -10);
        assert_eq!(state.selected(), Some(0));
    }

    #[test]
    fn move_sel_is_noop_on_empty_list() {
        let mut state = ListState::default();
        let empty: Vec<&Session> = Vec::new();
        move_sel(&mut state, &empty, 1);
        assert_eq!(state.selected(), None);
    }

    #[test]
    fn count_label_waits_for_warm_up_then_gives_up() {
        assert_eq!(count_label(Some(5), true), "5");
        assert_eq!(count_label(Some(5), false), "5");
        assert_eq!(count_label(None, true), "…");
        assert_eq!(count_label(None, false), "?");
    }

    #[test]
    fn confirm_requires_explicit_y() {
        assert_eq!(confirm_choice(KeyCode::Char('y')), Some(true));
        assert_eq!(confirm_choice(KeyCode::Char('Y')), Some(true));
        assert_eq!(confirm_choice(KeyCode::Char('n')), Some(false));
        assert_eq!(confirm_choice(KeyCode::Esc), Some(false));
        // Enter opened the modal; a double-tap must not resume through it.
        assert_eq!(confirm_choice(KeyCode::Enter), None);
    }

    #[test]
    fn ctrl_c_is_interrupt_but_plain_c_is_not() {
        assert!(is_interrupt(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        )));
        assert!(!is_interrupt(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE
        )));
    }
}
