//! `mcp-keepalive tui --replay <session.jsonl> [--stats-file <path>]`
//! — human-only 2-pane viewer for recorded sessions.
//!
//! This is an explicit subcommand, intercepted before the proxy CLI
//! like `init`. Proxy mode never touches the terminal: stdout stays
//! 100% raw JSON-RPC. The TUI only runs when a human asks for it.

use std::io::{self, IsTerminal};
use std::path::Path;

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Row, Table, Wrap};
use ratatui::{Frame, Terminal};
use serde_json::Value;

use crate::record::{load_recording, Record};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Timeline,
    Detail,
}

#[derive(Debug, Clone)]
pub struct TimelineItem {
    pub t_ms: u64,
    pub label: String,
    pub detail: String,
    pub is_event: bool,
    pub is_error: bool,
}

#[derive(Debug, Default, Clone)]
pub struct SessionStats {
    pub duration_ms: u64,
    pub spawns: u64,
    pub crashes: u64,
    pub restarts: u64,
    pub requests: u64,
    pub responses: u64,
    pub replays: u64,
}

pub struct App {
    pub items: Vec<TimelineItem>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub pane: Pane,
    pub filter: String,
    pub filtering: bool,
    pub detail_scroll: u16,
    pub stats: SessionStats,
    pub stats_file: Option<Value>,
    pub title: String,
}

/// NO_COLOR (https://no-color.org): any value disables TUI colors.
fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some()
}
fn style_fg(c: Color) -> Style {
    if no_color() {
        Style::default()
    } else {
        Style::default().fg(c)
    }
}
#[allow(dead_code)]
fn style_bg(c: Color) -> Style {
    if no_color() {
        Style::default()
    } else {
        Style::default().bg(c)
    }
}
#[allow(dead_code)]
fn style_fg_bg(fg: Color, bg: Color) -> Style {
    if no_color() {
        Style::default()
    } else {
        Style::default().fg(fg).bg(bg)
    }
}

fn message_label(rec: &Record) -> (String, bool) {
    let msg = rec.message.as_ref();
    let method = msg
        .and_then(|m| m.get("method"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let id = msg
        .and_then(|m| m.get("id"))
        .map(|i| i.to_string())
        .unwrap_or_default();
    let is_error = msg.map(|m| m.get("error").is_some()).unwrap_or(false);
    let arrow = match rec.dir.as_deref() {
        Some("client_to_server") => "client →",
        Some("server_to_proxy") => "server →",
        Some("proxy_to_client") => "proxy → client",
        Some("proxy_to_server") => "proxy → server",
        _ => "?",
    };
    let what = if !method.is_empty() {
        format!("{method} #{id}")
    } else if is_error {
        format!("error #{id}")
    } else {
        format!("result #{id}")
    };
    (format!("{arrow} {what}"), is_error)
}

pub fn items_from_records(records: &[Record]) -> (Vec<TimelineItem>, SessionStats) {
    let mut items = Vec::new();
    let mut stats = SessionStats::default();
    for rec in records {
        stats.duration_ms = stats.duration_ms.max(rec.t_ms);
        if rec.kind == "event" {
            let event = rec.event.clone().unwrap_or_default();
            match event.as_str() {
                "spawn" => {
                    stats.spawns += 1;
                    if stats.spawns > 1 {
                        stats.restarts += 1;
                    }
                }
                "crash" => stats.crashes += 1,
                _ => {}
            }
            items.push(TimelineItem {
                t_ms: rec.t_ms,
                label: format!("⚙ {event}"),
                detail: format!("event: {event}\nt_ms: {}", rec.t_ms),
                is_event: true,
                is_error: event == "crash",
            });
        } else {
            let (label, is_error) = message_label(rec);
            let method = rec
                .message
                .as_ref()
                .and_then(|m| m.get("method"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match rec.dir.as_deref() {
                Some("client_to_server") if !method.is_empty() => stats.requests += 1,
                Some("proxy_to_server") if !method.is_empty() => stats.replays += 1,
                Some("proxy_to_client") => stats.responses += 1,
                _ => {}
            }
            let detail = rec
                .message
                .as_ref()
                .map(|m| serde_json::to_string_pretty(m).unwrap_or_default())
                .unwrap_or_default();
            items.push(TimelineItem {
                t_ms: rec.t_ms,
                label,
                detail,
                is_event: false,
                is_error,
            });
        }
    }
    (items, stats)
}

impl App {
    pub fn new(items: Vec<TimelineItem>, stats: SessionStats, title: String) -> Self {
        let filtered = (0..items.len()).collect();
        Self {
            items,
            filtered,
            selected: 0,
            pane: Pane::Timeline,
            filter: String::new(),
            filtering: false,
            detail_scroll: 0,
            stats,
            stats_file: None,
            title,
        }
    }

    pub fn apply_filter(&mut self) {
        let needle = self.filter.to_lowercase();
        self.filtered = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                needle.is_empty()
                    || item.label.to_lowercase().contains(&needle)
                    || item.detail.to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();
        self.selected = 0;
        self.detail_scroll = 0;
    }

    pub fn move_selection(&mut self, delta: i64) {
        if self.filtered.is_empty() {
            return;
        }
        let max = self.filtered.len() as i64 - 1;
        self.selected = (self.selected as i64 + delta).clamp(0, max) as usize;
        self.detail_scroll = 0;
    }

    pub fn current(&self) -> Option<&TimelineItem> {
        self.filtered.get(self.selected).map(|&i| &self.items[i])
    }

    /// Returns true when the app should quit.
    pub fn on_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        if modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            return true;
        }
        if self.filtering {
            match code {
                KeyCode::Enter | KeyCode::Esc => self.filtering = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.apply_filter();
                }
                KeyCode::Char(c) => {
                    self.filter.push(c);
                    self.apply_filter();
                }
                _ => {}
            }
            return false;
        }
        match code {
            KeyCode::Char('q') => return true,
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Tab | KeyCode::BackTab => {
                self.pane = match self.pane {
                    Pane::Timeline => Pane::Detail,
                    Pane::Detail => Pane::Timeline,
                };
            }
            KeyCode::Down | KeyCode::Char('j') => match self.pane {
                Pane::Timeline => self.move_selection(1),
                Pane::Detail => self.detail_scroll = self.detail_scroll.saturating_add(1),
            },
            KeyCode::Up | KeyCode::Char('k') => match self.pane {
                Pane::Timeline => self.move_selection(-1),
                Pane::Detail => self.detail_scroll = self.detail_scroll.saturating_sub(1),
            },
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::Home | KeyCode::Char('g') => {
                self.selected = 0;
                self.detail_scroll = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.selected = self.filtered.len().saturating_sub(1);
                self.detail_scroll = 0;
            }
            _ => {}
        }
        false
    }
}

fn pane_style(active: bool) -> Style {
    if active {
        style_fg(Color::Cyan)
    } else {
        style_fg(Color::DarkGray)
    }
}

pub fn draw(frame: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(frame.area());
    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(chunks[0]);

    // Left: session timeline.
    let list_items: Vec<ListItem> = app
        .filtered
        .iter()
        .map(|&i| {
            let item = &app.items[i];
            let secs = item.t_ms as f64 / 1000.0;
            let color = if item.is_error {
                Color::Red
            } else if item.is_event {
                Color::Yellow
            } else if item.label.contains("result") {
                Color::Green
            } else {
                Color::White
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{secs:>8.3}s "), style_fg(Color::DarkGray)),
                Span::styled(item.label.clone(), style_fg(color)),
            ]))
        })
        .collect();
    let mut state = ListState::default();
    if !app.filtered.is_empty() {
        state.select(Some(app.selected));
    }
    let timeline = List::new(list_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(pane_style(app.pane == Pane::Timeline))
                .title(format!(" Timeline · {} ", app.title)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    frame.render_stateful_widget(timeline, panes[0], &mut state);

    // Right: stats table + selected event JSON.
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(10), Constraint::Min(3)])
        .split(panes[1]);
    let s = &app.stats;
    let mut rows = vec![
        Row::new(vec![
            "duration".into(),
            format!("{:.1}s", s.duration_ms as f64 / 1000.0),
        ]),
        Row::new(vec![
            "spawns / restarts".into(),
            format!("{} / {}", s.spawns, s.restarts),
        ]),
        Row::new(vec!["crashes".into(), s.crashes.to_string()]),
        Row::new(vec!["requests".into(), s.requests.to_string()]),
        Row::new(vec!["responses".into(), s.responses.to_string()]),
        Row::new(vec!["proxy replays".into(), s.replays.to_string()]),
    ];
    if let Some(sf) = &app.stats_file {
        if let Some(state) = sf.get("state").and_then(Value::as_str) {
            rows.push(Row::new(vec!["live state".into(), state.to_string()]));
        }
        if let Some(up) = sf.get("uptime_secs").and_then(Value::as_u64) {
            rows.push(Row::new(vec!["live uptime".into(), format!("{up}s")]));
        }
    }
    let table = Table::new(
        rows,
        [Constraint::Percentage(50), Constraint::Percentage(50)],
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(pane_style(app.pane == Pane::Detail))
            .title(" Session stats "),
    );
    frame.render_widget(table, right[0]);

    let detail = app
        .current()
        .map(|item| item.detail.clone())
        .unwrap_or_else(|| "no events match".to_string());
    let detail_widget = Paragraph::new(detail)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(pane_style(app.pane == Pane::Detail))
                .title(" Event JSON "),
        )
        .wrap(Wrap { trim: false })
        .scroll((app.detail_scroll, 0));
    frame.render_widget(detail_widget, right[1]);

    let bar = if app.filtering || !app.filter.is_empty() {
        format!(
            " /{}▌  {} matches · Enter done · Esc cancel ",
            app.filter,
            app.filtered.len()
        )
    } else {
        " ↑/↓ navigate · / filter · Tab switch pane · q quit ".to_string()
    };
    frame.render_widget(
        Paragraph::new(bar).style(style_fg(Color::DarkGray)),
        chunks[1],
    );
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("failed to enable raw mode")?;
        io::stdout()
            .execute(EnterAlternateScreen)
            .context("failed to enter alternate screen")?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
    }
}

pub fn run(replay: Option<&Path>, stats_file: Option<&Path>) -> Result<()> {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        anyhow::bail!(
            "mcp-keepalive tui needs an interactive terminal (TTY); \
             stdout/stdin is not a TTY. Run it directly in your terminal, \
             not through a pipe or an MCP client."
        );
    }
    let (items, stats, title) = match replay {
        Some(path) => {
            let records = load_recording(path)?;
            let (items, stats) = items_from_records(&records);
            (items, stats, path.display().to_string())
        }
        None => (
            Vec::new(),
            SessionStats::default(),
            "stats only".to_string(),
        ),
    };
    let mut app = App::new(items, stats, title);
    if let Some(path) = stats_file {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read stats file {}", path.display()))?;
        app.stats_file = Some(
            serde_json::from_str(&text)
                .with_context(|| format!("invalid stats JSON in {}", path.display()))?,
        );
    }

    // Restore the terminal even on panic.
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = io::stdout().execute(LeaveAlternateScreen);
        original_hook(info);
    }));

    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    loop {
        terminal.draw(|frame| draw(frame, &app))?;
        if let Event::Key(key) = event::read()? {
            if key.kind == KeyEventKind::Press && app.on_key(key.code, key.modifiers) {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::parse_recording;
    use ratatui::backend::TestBackend;

    const FIXTURE: &str = concat!(
        "{\"v\":1,\"seq\":1,\"t_ms\":0,\"kind\":\"event\",\"event\":\"spawn\",\"generation\":1}\n",
        "{\"v\":1,\"seq\":2,\"t_ms\":5,\"kind\":\"message\",\"dir\":\"client_to_server\",\"generation\":1,\"message\":{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}}\n",
        "{\"v\":1,\"seq\":3,\"t_ms\":20,\"kind\":\"message\",\"dir\":\"proxy_to_client\",\"generation\":1,\"message\":{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-01-01\"}}}\n",
        "{\"v\":1,\"seq\":4,\"t_ms\":900,\"kind\":\"event\",\"event\":\"crash\",\"generation\":1,\"reason\":\"EOF\"}\n",
        "{\"v\":1,\"seq\":5,\"t_ms\":1200,\"kind\":\"event\",\"event\":\"spawn\",\"generation\":2}\n",
        "{\"v\":1,\"seq\":6,\"t_ms\":1210,\"kind\":\"message\",\"dir\":\"proxy_to_server\",\"generation\":2,\"message\":{\"jsonrpc\":\"2.0\",\"id\":\"keepalive-1\",\"method\":\"initialize\",\"params\":{}}}\n",
        "{\"v\":1,\"seq\":7,\"t_ms\":1300,\"kind\":\"message\",\"dir\":\"client_to_server\",\"generation\":2,\"message\":{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}}\n",
    );

    fn fixture_app() -> App {
        let records = parse_recording(FIXTURE).unwrap();
        let (items, stats) = items_from_records(&records);
        App::new(items, stats, "fixture".into())
    }

    #[test]
    fn parses_timeline_and_stats() {
        let app = fixture_app();
        assert_eq!(app.items.len(), 7);
        assert_eq!(app.stats.spawns, 2);
        assert_eq!(app.stats.restarts, 1);
        assert_eq!(app.stats.crashes, 1);
        assert_eq!(app.stats.requests, 2);
        assert_eq!(app.stats.responses, 1);
        assert_eq!(app.stats.replays, 1);
        assert!(app.items[3].is_error, "crash highlighted");
        assert!(app.items[1].label.contains("initialize"));
    }

    #[test]
    fn navigation_and_filter() {
        let mut app = fixture_app();
        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.selected, 2);
        app.on_key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.selected, 1);
        app.on_key(KeyCode::Char('/'), KeyModifiers::NONE);
        for c in "crash".chars() {
            app.on_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        assert_eq!(app.filtered.len(), 1);
        assert!(app.current().unwrap().label.contains("crash"));
        app.on_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.on_key(KeyCode::Char('q'), KeyModifiers::NONE));
    }

    #[test]
    fn tab_switches_pane_and_ctrl_c_quits() {
        let mut app = fixture_app();
        app.on_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.pane, Pane::Detail);
        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.detail_scroll, 1);
        assert!(app.on_key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    }

    #[test]
    fn renders_two_panes_headless() {
        let app = fixture_app();
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Timeline"), "left pane: {text}");
        assert!(text.contains("Session stats"), "right pane");
        assert!(text.contains("Event JSON"));
        assert!(text.contains("navigate"), "shortcut bar");
        assert!(text.contains("crash"));
    }
}
