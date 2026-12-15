//! `d` — Daily drivers. Goal rows show what fills each slot now; `+` fans out to
//! the alternatives with a light each: 1 green (fine), 2 yellow, 3 red (hate),
//! ○ untried. When an app bothers him, this is "what else could I test".
use crate::goals::{Goal, Holder, Member};
use crate::ledger::Ledger;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq)]
enum Row {
    Goal(usize),
    Member(usize),
}

pub struct GoalsView {
    goals: Vec<Goal>,
    members: Vec<Member>,
    expanded: HashSet<String>,
    selection: ListState,
    /// Editing `because` for members[i].
    because: Option<(usize, String)>,
    /// The app `d` was pressed on: `a` on a goal row slots it there.
    origin: Option<(usize, String)>,
    /// `a` pressed; waiting for g(ui) / t(ui) for this goal.
    adding: Option<String>,
    message: String,
}

pub enum Outcome {
    Stay,
    Back,
}

fn light_color(light: Option<u8>) -> Color {
    match light {
        Some(1) => Color::Green,
        Some(2) => Color::Yellow,
        Some(3) => Color::Red,
        _ => Color::Reset,
    }
}

fn dot(m: &Member) -> &'static str {
    if m.light.is_some() { "●" } else { "○" }
}

fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return format!("{text}{}", " ".repeat(width - text.width()));
    }
    let mut out = String::new();
    for c in text.chars() {
        if out.width() + 1 >= width { break; }
        out.push(c);
    }
    format!("{out}…{}", " ".repeat(width.saturating_sub(out.width() + 1)))
}

impl GoalsView {
    /// Opens with the selected app's slots expanded and the cursor on it.
    pub fn open(ledger: &Ledger, app: Option<usize>) -> Self {
        let (goals, members) = ledger.goals();
        let mut view = Self {
            goals, members, expanded: HashSet::new(),
            selection: ListState::default().with_selected(Some(0)),
            because: None, adding: None, message: String::new(),
            origin: app.map(|i| (i, ledger.apps[i].name.clone())),
        };
        if let Some(index) = app {
            let mine: Vec<usize> = (0..view.members.len())
                .filter(|&i| view.members[i].holder == Holder::App(index)).collect();
            if mine.is_empty() {
                view.message = format!("{} fills no slot yet · pick a goal, press a", ledger.apps[index].name);
            } else {
                for &i in &mine { view.expanded.insert(view.members[i].goal.clone()); }
                view.select_member(mine[0]);
                view.message = "Alternatives below · 1 2 3 rate · ○ untried".into();
            }
        }
        if view.goals.is_empty() {
            view.message = "No goals yet: apptrack goals-import ~/Downloads/apptrack-goals.json".into();
        }
        view
    }

    fn of_goal(&self, goal: &str) -> Vec<usize> {
        let mut list: Vec<usize> = (0..self.members.len()).filter(|&i| self.members[i].goal == goal).collect();
        list.sort_by(|&a, &b| {
            let (a, b) = (&self.members[a], &self.members[b]);
            (&a.surface, a.rank(), a.name.to_lowercase()).cmp(&(&b.surface, b.rank(), b.name.to_lowercase()))
        });
        list
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (g, goal) in self.goals.iter().enumerate() {
            rows.push(Row::Goal(g));
            if self.expanded.contains(&goal.id) {
                rows.extend(self.of_goal(&goal.id).into_iter().map(Row::Member));
            }
        }
        rows
    }

    fn select_member(&mut self, member: usize) {
        let at = self.rows().iter().position(|r| *r == Row::Member(member));
        self.selection.select(at.or(Some(0)));
    }

    fn selected(&self) -> Option<Row> {
        self.rows().get(self.selection.selected().unwrap_or(0)).copied()
    }

    /// Write one mark, then re-read and keep the cursor on the same record and slot.
    fn mark(&mut self, ledger: &mut Ledger, i: usize, light: Option<u8>, current: bool, because: &str) {
        let (holder, slot) = (self.members[i].holder, self.members[i].slot());
        match ledger.mark_goal(holder, &slot, light, current, because) {
            Ok(()) => {
                let (goals, members) = ledger.goals();
                self.goals = goals;
                self.members = members;
                if let Some(j) = self.members.iter().position(|m| m.holder == holder && m.slot() == slot) {
                    self.select_member(j);
                }
            }
            Err(error) => self.message = format!("Not saved: {error:#}"),
        }
    }

    pub fn key(&mut self, key: KeyEvent, ledger: &mut Ledger) -> Outcome {
        if let Some(goal) = self.adding.take() {
            let surface = match key.code {
                KeyCode::Char('g') => "gui",
                KeyCode::Char('t') => "tui",
                _ => { self.message = "Not added".into(); return Outcome::Stay; }
            };
            let Some((app, name)) = self.origin.clone() else { return Outcome::Stay };
            let slot = format!("{goal}:{surface}");
            if self.members.iter().any(|m| m.holder == Holder::App(app) && m.slot() == slot) {
                self.message = format!("{name} is already in {slot}");
                return Outcome::Stay;
            }
            match ledger.mark_goal(Holder::App(app), &slot, None, false, "") {
                Ok(()) => {
                    let (goals, members) = ledger.goals();
                    self.goals = goals;
                    self.members = members;
                    self.expanded.insert(goal);
                    if let Some(j) = self.members.iter().position(|m| m.holder == Holder::App(app) && m.slot() == slot) {
                        self.select_member(j);
                    }
                    self.message = format!("{name} → {slot} · * daily driver · 1 2 3 rate");
                }
                Err(error) => self.message = format!("Not saved: {error:#}"),
            }
            return Outcome::Stay;
        }
        if let Some((i, text)) = &mut self.because {
            let i = *i;
            match key.code {
                KeyCode::Esc => self.because = None,
                KeyCode::Backspace => { text.pop(); }
                KeyCode::Char(c) => text.push(c),
                KeyCode::Enter => {
                    let text = text.clone();
                    self.because = None;
                    let m = self.members[i].clone();
                    self.mark(ledger, i, m.light, m.current, &text);
                    self.message = format!("{} · {}: saved", m.name, m.slot());
                }
                _ => {}
            }
            return Outcome::Stay;
        }
        self.message.clear();
        let rows = self.rows();
        let at = self.selection.selected().unwrap_or(0).min(rows.len().saturating_sub(1));
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Back,
            KeyCode::Down | KeyCode::Char('j') => self.selection.select(Some((at + 1).min(rows.len().saturating_sub(1)))),
            KeyCode::Up | KeyCode::Char('k') => self.selection.select(Some(at.saturating_sub(1))),
            KeyCode::PageDown => self.selection.select(Some((at + 10).min(rows.len().saturating_sub(1)))),
            KeyCode::PageUp => self.selection.select(Some(at.saturating_sub(10))),
            KeyCode::Char('+' | '=') | KeyCode::Right | KeyCode::Enter => match rows.get(at) {
                Some(Row::Goal(g)) => {
                    let id = self.goals[*g].id.clone();
                    if !self.expanded.remove(&id) || key.code == KeyCode::Right { self.expanded.insert(id); }
                }
                Some(Row::Member(i)) => {
                    let m = &self.members[*i];
                    self.message = [m.description.as_str(), m.because.as_str()]
                        .iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · why: ");
                }
                None => {}
            },
            KeyCode::Char('-') | KeyCode::Left => {
                let goal = match rows.get(at) {
                    Some(Row::Goal(g)) => self.goals[*g].id.clone(),
                    Some(Row::Member(i)) => self.members[*i].goal.clone(),
                    None => return Outcome::Stay,
                };
                self.expanded.remove(&goal);
                let g = self.goals.iter().position(|x| x.id == goal).unwrap_or(0);
                let to = self.rows().iter().position(|r| *r == Row::Goal(g));
                self.selection.select(to);
            }
            KeyCode::Char(c @ ('1' | '2' | '3' | '0')) => {
                if let Some(Row::Member(i)) = rows.get(at) {
                    let m = self.members[*i].clone();
                    let light = c.to_digit(10).filter(|&n| n > 0).map(|n| n as u8);
                    self.mark(ledger, *i, light, m.current, &m.because);
                    if light.is_some() {
                        // Ask why while it's fresh; Esc keeps the old reason.
                        if let Some(Row::Member(j)) = self.selected() { self.because = Some((j, m.because)); }
                    }
                }
            }
            KeyCode::Char('*') => {
                if let Some(Row::Member(i)) = rows.get(at) {
                    let m = self.members[*i].clone();
                    self.mark(ledger, *i, m.light, !m.current, &m.because);
                }
            }
            KeyCode::Char('w') => {
                if let Some(Row::Member(i)) = rows.get(at) { self.because = Some((*i, self.members[*i].because.clone())); }
            }
            KeyCode::Char('a') => {
                let goal = match rows.get(at) {
                    Some(Row::Goal(g)) => self.goals[*g].id.clone(),
                    Some(Row::Member(i)) => self.members[*i].goal.clone(),
                    None => return Outcome::Stay,
                };
                match &self.origin {
                    Some((_, name)) => {
                        self.message = format!("Add {name} to {goal} as: g gui · t tui · other key cancels");
                        self.adding = Some(goal);
                    }
                    None => self.message = "Open with d on an app to slot it".into(),
                }
            }
            KeyCode::Char('E') => {
                if self.expanded.len() == self.goals.len() { self.expanded.clear(); }
                else { self.expanded = self.goals.iter().map(|g| g.id.clone()).collect(); }
            }
            _ => {}
        }
        Outcome::Stay
    }

    fn goal_line(&self, g: usize, width: usize) -> Line<'static> {
        let goal = &self.goals[g];
        let members = self.of_goal(&goal.id);
        let mut surfaces: Vec<String> = members.iter().map(|&i| self.members[i].surface.clone()).collect();
        surfaces.dedup();
        let name_w = 24.min(width.saturating_sub(10));
        let mut spans = vec![Span::styled(
            format!("{} {}", if self.expanded.contains(&goal.id) { "▾" } else { "▸" }, fit(&goal.name, name_w)),
            Style::default().add_modifier(Modifier::BOLD),
        )];
        let cell = (width.saturating_sub(name_w + 2) / surfaces.len().max(1)).max(12);
        for surface in surfaces {
            let here: Vec<&Member> = members.iter().map(|&i| &self.members[i]).filter(|m| m.surface == surface).collect();
            let current = here.iter().find(|m| m.current);
            let others = here.len() - usize::from(current.is_some());
            let label = current.map_or("—".to_string(), |m| m.name.clone());
            let lead = format!(" {surface} ");
            let tail = format!(" +{others}");
            let room = cell.saturating_sub(lead.width() + tail.width() + 2);
            spans.push(Span::styled(lead, Style::default().add_modifier(Modifier::DIM)));
            spans.push(Span::styled(
                // Unrated daily driver: ◆, so ○ only ever means untried.
                current.map_or(" ", |m| if m.light.is_some() { "●" } else { "◆" }).to_string(),
                Style::default().fg(light_color(current.and_then(|m| m.light))),
            ));
            spans.push(Span::raw(format!(" {}", fit(&label, room))));
            spans.push(Span::styled(tail, Style::default().add_modifier(Modifier::DIM)));
        }
        Line::from(spans)
    }

    fn member_line(&self, i: usize) -> Line<'static> {
        let m = &self.members[i];
        let note = if m.because.is_empty() { m.description.clone() } else { format!("why: {}", m.because) };
        Line::from(vec![
            Span::styled(format!("   {} ", m.surface), Style::default().add_modifier(Modifier::DIM)),
            Span::styled(dot(m), Style::default().fg(light_color(m.light))),
            Span::styled(
                format!(" {}{}", m.name, if m.current { " ◆ daily" } else { "" }),
                if m.current { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() },
            ),
            Span::styled(
                if matches!(m.holder, Holder::Nix(_)) { " (nix)" } else { "" },
                Style::default().add_modifier(Modifier::DIM),
            ),
            Span::styled(if note.is_empty() { String::new() } else { format!("  — {note}") }, Style::default().add_modifier(Modifier::DIM)),
        ])
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let rows = self.rows();
        self.selection.select(if rows.is_empty() { None } else { Some(self.selection.selected().unwrap_or(0).min(rows.len() - 1)) });
        let areas = Layout::vertical([Constraint::Length(2), Constraint::Min(1), Constraint::Length(2)]).split(frame.area());
        let count = |l: Option<u8>| self.members.iter().filter(|m| m.light == l).count();
        let heading = Line::from(vec![
            Span::styled(" Daily drivers", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(format!(" · {} goals  ", self.goals.len())),
            Span::styled("●", Style::default().fg(Color::Green)), Span::raw(format!("1 fine {}  ", count(Some(1)))),
            Span::styled("●", Style::default().fg(Color::Yellow)), Span::raw(format!("2 meh {}  ", count(Some(2)))),
            Span::styled("●", Style::default().fg(Color::Red)), Span::raw(format!("3 hate {}  ", count(Some(3)))),
            Span::raw(format!("○ untried {}", count(None))),
        ]);
        frame.render_widget(Paragraph::new(heading).block(Block::default().borders(Borders::BOTTOM)), areas[0]);
        let width = areas[1].width.saturating_sub(2) as usize;
        let items: Vec<ListItem> = rows.iter().map(|row| ListItem::new(match row {
            Row::Goal(g) => self.goal_line(*g, width),
            Row::Member(i) => self.member_line(*i),
        })).collect();
        frame.render_stateful_widget(
            List::new(items).highlight_symbol("› ").highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
            areas[1], &mut self.selection,
        );
        let footer = if let Some((i, text)) = &self.because {
            format!("Why ({}, {}): {text}▏\nEnter save · Esc keep old reason", self.members[*i].name, self.members[*i].slot())
        } else if !self.message.is_empty() {
            self.message.clone()
        } else {
            let add = self.origin.as_ref().map_or(String::new(), |(_, n)| format!(" · a add {n} here"));
            format!("↑↓ move · +/− fold · E all · Enter note · 1 fine 2 meh 3 hate 0 untried\n* daily driver · w why{add} · Esc back")
        };
        frame.render_widget(Paragraph::new(footer).wrap(Wrap { trim: false }), areas[2]);
    }
}
