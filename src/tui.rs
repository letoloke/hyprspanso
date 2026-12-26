//! Fuzzy search window. Runs in a terminal, picks a trigger, hands it to the
//! daemon over the IPC socket, then exits so focus returns to where you were.

use crate::config::{self, MatchEntry};
use crate::matcher;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub fn run(target: Option<String>) -> Result<()> {
    let root = config::config_root();
    let set = config::load(&root);
    let sock = crate::daemon::socket_path();

    let mut app = App {
        entries: set.entries,
        skipped: set.skipped.len(),
        query: String::new(),
        visible: Vec::new(),
        selected: 0,
        list_state: ListState::default(),
        status: String::new(),
        stream: None,
        target,
        root,
        sock,
        adding: None,
    };
    app.refresh();
    app.connect();

    let mut terminal = ratatui::init();
    let result = app.event_loop(&mut terminal);
    ratatui::restore();
    result
}

struct App {
    entries: Vec<MatchEntry>,
    skipped: usize,
    query: String,
    visible: Vec<usize>,
    selected: usize,
    list_state: ListState,
    status: String,
    stream: Option<UnixStream>,
    target: Option<String>,
    root: PathBuf,
    sock: PathBuf,
    adding: Option<AddMatchForm>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddField {
    Trigger,
    Replace,
}

struct AddMatchForm {
    trigger: String,
    replace: String,
    focus: AddField,
    error: Option<String>,
}

impl AddMatchForm {
    fn new(trigger: String) -> Self {
        Self {
            trigger,
            replace: String::new(),
            focus: AddField::Trigger,
            error: None,
        }
    }
}

impl App {
    /// Holds the IPC connection open for the whole session: the daemon pauses
    /// expansion while a SEARCH client is connected.
    fn connect(&mut self) -> bool {
        match UnixStream::connect(&self.sock) {
            Ok(mut stream) => {
                if writeln!(stream, "SEARCH").is_ok() && stream.flush().is_ok() {
                    self.stream = Some(stream);
                    self.status = format!("daemon ok · {}", self.sock.display());
                    return true;
                }
                self.stream = None;
                self.status = "daemon did not answer on the socket".to_string();
                false
            }
            Err(err) => {
                self.stream = None;
                self.status =
                    format!("daemon NOT running ({err}) — systemctl --user start hyprspanso");
                false
            }
        }
    }

    fn send_selection(&mut self, trigger: &str, relation: usize) -> Result<()> {
        if self.stream.is_none() && !self.connect() {
            anyhow::bail!("daemon is not running");
        }
        let stream = self.stream.as_mut().expect("connected above");
        if let Some(target) = &self.target {
            writeln!(stream, "TARGET\t{target}")?;
        }
        writeln!(stream, "SELECT\t{trigger}\t{relation}")?;
        stream.flush()?;
        Ok(())
    }

    fn refresh(&mut self) {
        self.visible = rank(&self.entries, &self.query);
        self.selected = 0;
        self.list_state.select(Some(0));
        self.list_state = ListState::default().with_selected(Some(0));
    }

    /// The file behind the highlighted match; with an empty list, the main
    /// match file (base.yml/yaml).
    fn target_file(&self) -> Option<PathBuf> {
        if let Some(&index) = self.visible.get(self.selected) {
            return Some(self.entries[index].path.clone());
        }
        let dir = config::match_dir(&self.root);
        for name in ["base.yml", "base.yaml"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// Leave the TUI for a terminal editor, then come back and reload: the
    /// file may have gained or lost matches while it was open.
    fn edit(&mut self, terminal: &mut ratatui::DefaultTerminal, path: &Path) -> Result<()> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());

        ratatui::restore();
        let outcome = editor_command(path).status();
        *terminal = ratatui::init();
        // Drop keys the editor may have left in the tty buffer, so they do not
        // land in the query box (or trigger a selection) on the way back.
        while event::poll(Duration::from_millis(0))? {
            let _ = event::read()?;
        }
        self.reload();

        self.status = match outcome {
            Ok(status) if status.success() => format!("opened {name}"),
            Ok(status) => format!("editor exited with {status} ({name})"),
            Err(err) => format!("cannot start editor: {err}"),
        };
        Ok(())
    }

    fn reload(&mut self) {
        let set = config::load(&self.root);
        self.entries = set.entries;
        self.skipped = set.skipped.len();
        self.refresh();
        self.status = format!("reloaded {} matches", self.entries.len());
    }

    fn open_add_form(&mut self) {
        let prefill = self.query.clone();
        self.adding = Some(AddMatchForm::new(prefill));
    }

    fn handle_add_paste(&mut self, text: &str) {
        let Some(form) = self.adding.as_mut() else {
            return;
        };
        match form.focus {
            AddField::Trigger => {
                form.trigger
                    .extend(text.chars().filter(|c| !c.is_control()));
            }
            AddField::Replace => {
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                form.replace.push_str(&normalized);
            }
        }
        form.error = None;
    }

    fn handle_add_key(&mut self, key: crossterm::event::KeyEvent, ctrl: bool, alt: bool) {
        if key.code == KeyCode::Esc {
            self.adding = None;
            return;
        }
        let mut save = false;
        {
            let Some(form) = self.adding.as_mut() else {
                return;
            };
            form.error = None;
            match key.code {
                KeyCode::Tab | KeyCode::Down => {
                    form.focus = if form.focus == AddField::Trigger {
                        AddField::Replace
                    } else {
                        AddField::Trigger
                    };
                }
                KeyCode::BackTab | KeyCode::Up => {
                    form.focus = if form.focus == AddField::Replace {
                        AddField::Trigger
                    } else {
                        AddField::Replace
                    };
                }
                KeyCode::Enter if alt => {
                    if form.focus == AddField::Replace {
                        form.replace.push('\n');
                    }
                }
                KeyCode::Char('j') if ctrl => {
                    if form.focus == AddField::Replace {
                        form.replace.push('\n');
                    }
                }
                KeyCode::Char('s') if ctrl => save = true,
                KeyCode::Enter => match form.focus {
                    AddField::Trigger => {
                        if form.trigger.trim().is_empty() {
                            form.error = Some("trigger is required".into());
                        } else {
                            form.focus = AddField::Replace;
                        }
                    }
                    AddField::Replace => save = true,
                },
                KeyCode::Backspace => match form.focus {
                    AddField::Trigger => {
                        form.trigger.pop();
                    }
                    AddField::Replace => {
                        form.replace.pop();
                    }
                },
                KeyCode::Char('u') if ctrl => match form.focus {
                    AddField::Trigger => form.trigger.clear(),
                    AddField::Replace => form.replace.clear(),
                },
                KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => match form.focus {
                    AddField::Trigger => form.trigger.push(c),
                    AddField::Replace => form.replace.push(c),
                },
                _ => {}
            }
        }
        if save {
            self.save_add_form();
        }
    }

    fn save_add_form(&mut self) {
        let Some(form) = self.adding.as_ref() else {
            return;
        };
        let trigger = form.trigger.clone();
        let replace = form.replace.clone();
        if trigger.trim().is_empty() {
            if let Some(f) = self.adding.as_mut() {
                f.error = Some("trigger is required".into());
            }
            return;
        }
        if replace.is_empty() {
            if let Some(f) = self.adding.as_mut() {
                f.error = Some("replace text is required".into());
                f.focus = AddField::Replace;
            }
            return;
        }
        match config::append_tui_match(&self.root, &trigger, &replace) {
            Ok(path) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.display().to_string());
                self.adding = None;
                self.query.clear();
                self.reload();
                if let Some(pos) = self.visible.iter().position(|&index| {
                    self.entries[index].path == path
                        && self.entries[index].trigger == trigger
                }) {
                    self.selected = pos;
                    self.list_state.select(Some(pos));
                }
                // Ask the daemon to reload now so selecting the new match
                // immediately afterwards sees it in the engine too.
                if let Some(stream) = self.stream.as_mut() {
                    let _ = writeln!(stream, "RELOAD");
                    let _ = stream.flush();
                }
                self.status = format!("added '{}' to {name}", trigger.escape_debug());
            }
            Err(err) => {
                if let Some(f) = self.adding.as_mut() {
                    f.error = Some(err.to_string());
                }
            }
        }
    }

    fn event_loop(&mut self, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
        loop {
            terminal.draw(|frame| self.draw(frame))?;

            if !event::poll(Duration::from_millis(150))? {
                continue;
            }
            let (key, ctrl, alt) = match event::read()? {
                Event::Paste(text) => {
                    if self.adding.is_some() {
                        self.handle_add_paste(&text);
                    }
                    continue;
                }
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    let alt = key.modifiers.contains(KeyModifiers::ALT);
                    (key, ctrl, alt)
                }
                _ => continue,
            };
            if self.adding.is_some() {
                self.handle_add_key(key, ctrl, alt);
                continue;
            }

            match key.code {
                KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if ctrl => return Ok(()),
                KeyCode::Enter => {
                    if let Some(&index) = self.visible.get(self.selected) {
                        let trigger = self.entries[index].trigger.clone();
                        let relation = self.entries[..index]
                            .iter()
                            .filter(|entry| entry.trigger == trigger)
                            .count();
                        match self.send_selection(&trigger, relation) {
                            Ok(()) => return Ok(()),
                            Err(err) => {
                                self.status = format!("cannot reach daemon: {err}");
                            }
                        }
                    }
                }
                KeyCode::Down => self.move_by(1),
                KeyCode::Up => self.move_by(-1),
                KeyCode::PageDown => self.move_by(10),
                KeyCode::PageUp => self.move_by(-10),
                KeyCode::Char('n') if ctrl => self.move_by(1),
                KeyCode::Char('p') if ctrl => self.move_by(-1),
                KeyCode::Char('e') if ctrl => {
                    if let Some(path) = self.target_file() {
                        self.edit(terminal, &path)?;
                    }
                }
                KeyCode::Char('a') if ctrl => self.open_add_form(),
                KeyCode::Char('u') if ctrl => {
                    self.query.clear();
                    self.refresh();
                }
                KeyCode::Char('w') if ctrl => {
                    while let Some(c) = self.query.pop() {
                        if c.is_alphanumeric() {
                            break;
                        }
                    }
                    while self.query.chars().last().map(char::is_alphanumeric) == Some(true) {
                        self.query.pop();
                    }
                    self.refresh();
                }
                KeyCode::Backspace => {
                    self.query.pop();
                    self.refresh();
                }
                KeyCode::F(5) => self.reload(),
                KeyCode::Char('j') if alt => self.move_by(1),
                KeyCode::Char('k') if alt => self.move_by(-1),
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.query.push(c);
                    self.refresh();
                }
                _ => {}
            }
        }
    }

    fn move_by(&mut self, delta: i32) {
        if self.visible.is_empty() {
            return;
        }
        let len = self.visible.len() as i32;
        self.selected = (self.selected as i32 + delta).rem_euclid(len) as usize;
        self.list_state.select(Some(self.selected));
    }

    fn draw(&mut self, frame: &mut Frame) {
        let areas = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(frame.area());

        let title = format!(
            " hyprspanso · {} matches{} ",
            self.entries.len(),
            if self.skipped > 0 {
                format!(" ({} skipped)", self.skipped)
            } else {
                String::new()
            }
        );

        let query = Paragraph::new(Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan)),
            Span::raw(self.query.as_str()),
            Span::styled("▏", Style::default().fg(Color::DarkGray)),
        ]))
        .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(query, areas[0]);

        let columns = Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(areas[1]);

        let items: Vec<ListItem> = self
            .visible
            .iter()
            .map(|&index| {
                let entry = &self.entries[index];
                let mut tags = Vec::new();
                if entry.word {
                    tags.push("word");
                }
                if entry.force_clipboard {
                    tags.push("clip");
                }
                let tag = if tags.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", tags.join(","))
                };
                let preview = match (&entry.label, &entry.form) {
                    (Some(label), _) => label.clone(),
                    (None, Some(form)) => format!("(form) {}", first_line(&form.template)),
                    (None, None) => first_line(&matcher::render(entry)),
                };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        entry.trigger.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(tag, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("   {preview}"),
                        Style::default().fg(Color::Gray),
                    ),
                ]))
            })
            .collect();

        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL).title(" trigger / replace "))
            .highlight_style(
                Style::default()
                    .bg(Color::Indexed(236))
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▸ ");
        frame.render_stateful_widget(list, columns[0], &mut self.list_state);

        let preview = if let Some(&index) = self.visible.get(self.selected) {
            let entry = &self.entries[index];
            let body = match &entry.form {
                Some(form) => form.template.clone(),
                None => matcher::render(entry),
            };
            let mut lines = vec![
                Line::from(Span::styled(
                    &entry.trigger,
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    match (&entry.label, entry.form.is_some()) {
                        (Some(_), true) => "label · interactive form",
                        (Some(_), false) => "label",
                        (None, true) => "interactive form",
                        (None, false) => "",
                    },
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
            ];
            for line in body.split('\n') {
                lines.push(Line::from(line.to_string()));
            }
            Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" replace · {} ", entry.source)),
            )
            .wrap(Wrap { trim: false })
        } else {
            Paragraph::new("no match")
                .block(Block::default().borders(Borders::ALL).title(" replace "))
        };
        frame.render_widget(preview, columns[1]);

        let help = Line::from(vec![
            Span::styled("↑↓", Style::default().fg(Color::Cyan)),
            Span::raw(" move  "),
            Span::styled("Enter", Style::default().fg(Color::Cyan)),
            Span::raw(" insert  "),
            Span::styled("Ctrl-A", Style::default().fg(Color::Cyan)),
            Span::raw(" add  "),
            Span::styled("Ctrl-E", Style::default().fg(Color::Cyan)),
            Span::raw(" edit  "),
            Span::styled("Esc", Style::default().fg(Color::Cyan)),
            Span::raw(" quit  "),
            Span::styled("Ctrl-U", Style::default().fg(Color::Cyan)),
            Span::raw(" clear  "),
            Span::styled("F5", Style::default().fg(Color::Cyan)),
            Span::raw(" reload"),
        ]);
        let footer = Paragraph::new(vec![
            help,
            Line::from(Span::styled(
                self.status.clone(),
                Style::default().fg(Color::DarkGray),
            )),
        ]);
        frame.render_widget(footer, areas[2]);

        if let Some(form) = &self.adding {
            self.draw_add_modal(frame, form);
        }
    }

    fn draw_add_modal(&self, frame: &mut Frame, form: &AddMatchForm) {
        let area = frame.area();
        let avail_w = area.width.saturating_sub(4);
        let width = avail_w.min(78).max(avail_w.min(44));
        let avail_h = area.height.saturating_sub(4);
        let height = avail_h.min(16).max(avail_h.min(10));
        let pop = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, pop);
        frame.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" new match · {} ", if let Some(err) = &form.error { err.as_str() } else { "saved to hyprspanso.yml" }))
                .border_style(if form.error.is_some() {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default().fg(Color::Cyan)
                }),
            pop,
        );
        let inner = Rect {
            x: pop.x + 1,
            y: pop.y + 1,
            width: pop.width.saturating_sub(2),
            height: pop.height.saturating_sub(2),
        };
        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .split(inner);

        let trigger_focused = form.focus == AddField::Trigger;
        let trigger_block = Block::default()
            .borders(Borders::ALL)
            .title(if trigger_focused { " trigger ● " } else { " trigger " })
            .border_style(if trigger_focused {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::DarkGray)
            });
        let mut trigger_line = vec![Span::raw(form.trigger.as_str())];
        if trigger_focused {
            trigger_line.push(Span::styled("▏", Style::default().fg(Color::Cyan)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(trigger_line)).block(trigger_block),
            chunks[0],
        );

        let replace_focused = form.focus == AddField::Replace;
        let replace_block = Block::default()
            .borders(Borders::ALL)
            .title(if replace_focused {
                " replace ● · Alt+Enter newline "
            } else {
                " replace "
            })
            .border_style(if replace_focused {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::DarkGray)
            });
        let mut replace_text = form.replace.clone();
        if replace_focused {
            replace_text.push('▏');
        }
        frame.render_widget(
            Paragraph::new(replace_text)
                .block(replace_block)
                .wrap(Wrap { trim: false }),
            chunks[1],
        );

        let hint = Line::from(vec![
            Span::styled("Tab", Style::default().fg(Color::Cyan)),
            Span::raw(" switch  "),
            Span::styled("Enter", Style::default().fg(Color::Cyan)),
            Span::raw(" next/save  "),
            Span::styled("Alt+Enter", Style::default().fg(Color::Cyan)),
            Span::raw(" newline  "),
            Span::styled("Esc", Style::default().fg(Color::Cyan)),
            Span::raw(" cancel"),
        ]);
        frame.render_widget(Paragraph::new(hint), chunks[2]);
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("");
    let mut out: String = line.chars().take(80).collect();
    if line.chars().count() > 80 || text.lines().count() > 1 {
        out.push('…');
    }
    out
}

/// Empty query keeps espanso's order (file order), otherwise a small fuzzy
/// score over trigger and replace text.
fn rank(entries: &[MatchEntry], query: &str) -> Vec<usize> {
    if query.trim().is_empty() {
        return (0..entries.len()).collect();
    }
    let needle = query.trim();
    let mut scored: Vec<(i32, usize)> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let trigger = fuzzy(&entry.trigger, needle);
            let replace = fuzzy(&entry.replace, needle);
            let score = match (trigger, replace) {
                (Some(t), Some(r)) => (t + 20).max(r),
                (Some(t), None) => t + 20,
                (None, Some(r)) => r,
                (None, None) => return None,
            };
            Some((score, index))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, index)| index).collect()
}

fn fuzzy(haystack: &str, needle: &str) -> Option<i32> {
    let hay: Vec<char> = haystack.to_lowercase().chars().collect();
    let needle: Vec<char> = needle.to_lowercase().chars().collect();
    if needle.is_empty() {
        return Some(0);
    }
    let mut hay_index = 0;
    let mut last: Option<usize> = None;
    let mut score = 0;
    for wanted in needle {
        while hay_index < hay.len() && hay[hay_index] != wanted {
            hay_index += 1;
        }
        if hay_index >= hay.len() {
            return None;
        }
        let mut bonus = 10;
        if last.map(|l| hay_index == l + 1).unwrap_or(false) {
            bonus += 15;
        }
        if hay_index == 0
            || !hay[hay_index - 1].is_alphanumeric()
        {
            bonus += 10;
        }
        score += bonus;
        last = Some(hay_index);
        hay_index += 1;
    }
    Some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(trigger: &str, replace: &str) -> MatchEntry {
        MatchEntry {
            trigger: trigger.into(),
            replace: replace.into(),
            word: false,
            propagate_case: false,
            force_clipboard: false,
            source: "test".into(),
            path: std::path::PathBuf::from("test.yml"),
            vars: Vec::new(),
            form: None,
            label: None,
        }
    }

    #[test]
    fn fuzzy_is_subsequence_and_case_insensitive() {
        assert!(fuzzy(":bookingan", "bkn").is_some());
        assert!(fuzzy("Be Right Back", "brb").is_some());
        assert!(fuzzy("booking", "xyz").is_none());
    }

    #[test]
    fn fuzzy_prefers_contiguous() {
        let contiguous = fuzzy("lavanderias", "lavan").unwrap();
        let scattered = fuzzy("l-a-v-a-n", "lavan").unwrap();
        assert!(contiguous > scattered);
    }

    #[test]
    fn add_form_prefills_query() {
        let form = AddMatchForm::new("ingreso".into());
        assert_eq!(form.trigger, "ingreso");
        assert_eq!(form.focus, AddField::Trigger);
        assert!(form.replace.is_empty());
    }

    #[test]
    fn rank_matches_replace_text_too() {
        let entries = vec![
            entry(":shrug", "¯\\_(ツ)_/¯"),
            entry(":sig", "Best regards,\nRicardo"),
            entry(":bank", "BBVA 0123456789"),
        ];
        let by_trigger = rank(&entries, "sig");
        assert_eq!(by_trigger.first().copied(), Some(1));
        let by_replace = rank(&entries, "bbva");
        assert_eq!(by_replace.first().copied(), Some(2));
    }
}

/// $VISUAL, then $EDITOR (run through sh so values like
/// "omarchy-launch-editor --inline" work), then Omarchy's editor launcher.
fn editor_command(path: &Path) -> Command {
    let configured = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|value| !value.trim().is_empty())
        });

    if let Some(editor) = configured {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("exec {editor} \"$1\""))
            .arg("sh")
            .arg(path);
        return cmd;
    }

    let launcher = if which("omarchy-launch-editor") {
        "omarchy-launch-editor"
    } else {
        "xdg-open"
    };
    let mut cmd = Command::new(launcher);
    cmd.arg(path);
    cmd
}

fn which(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .any(|path| path.is_file())
        })
        .unwrap_or(false)
}
