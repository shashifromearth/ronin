//! Ronin's terminal UI: the runs and drafts of one Ronin install, live.
//!
//! ```text
//! Tab / 1 / 2   runs ⇄ drafts          ↑ ↓ / j k   select          Enter   details
//! a             approve draft          s           send approved   x       reject draft
//! c             cancel run             r           requeue run     g       refresh
//! q / Esc       quit (Esc also closes details and prompts)
//! ```
//!
//! Every decision asks for `y` first, and goes through `Services` exactly like the CLI: an
//! approval here is recorded under the configured human name, and sending still passes the gate.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Tabs, Wrap};
use ronin_core::audit::Actor;
use ronin_core::draft::{Draft, DraftStatus};
use ronin_core::policy::Approval;
use ronin_core::run::{Run, RunState};
use ronin_core::traits::store::{DraftFilter, RunFilter};
use ronin_core::{Result, RoninError};
use ronin_scheduler::Scheduler;

#[derive(Debug, Clone)]
pub struct TuiConfig {
    /// The human the TUI acts as: recorded on approvals, rejections and sends.
    pub actor: String,
    pub refresh: Duration,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            actor: "operator".into(),
            refresh: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Runs,
    Drafts,
}

/// A decision waiting for `y`.
#[derive(Debug, Clone, PartialEq)]
pub enum Pending {
    Approve(Draft),
    Send(Draft),
    Reject(Draft),
    Cancel(Run),
    Requeue(Run),
}

impl Pending {
    fn question(&self) -> String {
        match self {
            Self::Approve(d) => format!("Approve the draft to {}:{}?", d.target.channel, d.target.address),
            Self::Send(d) => format!(
                "Send the approved draft to {}:{} now?",
                d.target.channel, d.target.address
            ),
            Self::Reject(d) => format!("Reject the draft to {}:{}?", d.target.channel, d.target.address),
            Self::Cancel(r) => format!("Cancel run {} ({})?", short(&r.id.to_string()), r.task_key),
            Self::Requeue(r) => format!("Requeue run {} ({})?", short(&r.id.to_string()), r.task_key),
        }
    }
}

/// Everything the screen shows. Pure data, so rendering is testable.
pub struct App {
    pub tab: Tab,
    pub runs: Vec<Run>,
    pub drafts: Vec<Draft>,
    pub runs_state: TableState,
    pub drafts_state: TableState,
    pub detail: bool,
    pub pending: Option<Pending>,
    pub message: Option<(String, bool)>,
    pub actor: String,
    pub send_policy: String,
    pub quit: bool,
}

impl App {
    pub fn new(actor: impl Into<String>, send_policy: impl Into<String>) -> Self {
        Self {
            tab: Tab::Drafts,
            runs: Vec::new(),
            drafts: Vec::new(),
            runs_state: TableState::default(),
            drafts_state: TableState::default(),
            detail: false,
            pending: None,
            message: None,
            actor: actor.into(),
            send_policy: send_policy.into(),
            quit: false,
        }
    }

    pub fn set_data(&mut self, mut runs: Vec<Run>, drafts: Vec<Draft>) {
        runs.reverse(); // newest first
        let keep = |state: &mut TableState, len: usize| {
            state.select(match (state.selected(), len) {
                (_, 0) => None,
                (Some(i), n) => Some(i.min(n - 1)),
                (None, _) => Some(0),
            });
        };
        keep(&mut self.runs_state, runs.len());
        keep(&mut self.drafts_state, drafts.len());
        self.runs = runs;
        self.drafts = drafts;
    }

    pub fn selected_run(&self) -> Option<&Run> {
        self.runs_state.selected().and_then(|i| self.runs.get(i))
    }

    pub fn selected_draft(&self) -> Option<&Draft> {
        self.drafts_state.selected().and_then(|i| self.drafts.get(i))
    }

    fn info(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false));
    }

    fn error(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true));
    }

    fn step(&mut self, delta: isize) {
        let (state, len) = match self.tab {
            Tab::Runs => (&mut self.runs_state, self.runs.len()),
            Tab::Drafts => (&mut self.drafts_state, self.drafts.len()),
        };
        if len == 0 {
            return;
        }
        let current = state.selected().unwrap_or(0) as isize;
        state.select(Some((current + delta).clamp(0, len as isize - 1) as usize));
    }

    /// Handles a key. Returns a decision once the user confirmed it with `y`.
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Pending> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if let Some(pending) = self.pending.take() {
            return match key.code {
                KeyCode::Char('y' | 'Y') => Some(pending),
                _ => {
                    self.info("Cancelled; nothing changed.");
                    None
                }
            };
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc if self.detail => self.detail = false,
            KeyCode::Esc => self.quit = true,
            KeyCode::Tab | KeyCode::BackTab => {
                self.tab = if self.tab == Tab::Runs { Tab::Drafts } else { Tab::Runs };
                self.detail = false;
            }
            KeyCode::Char('1') => self.tab = Tab::Runs,
            KeyCode::Char('2') => self.tab = Tab::Drafts,
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(10),
            KeyCode::PageUp => self.step(-10),
            KeyCode::Enter => self.detail = !self.detail,
            KeyCode::Char(c) => self.ask(c),
            _ => {}
        }
        None
    }

    fn ask(&mut self, c: char) {
        let pending = match (self.tab, c) {
            (Tab::Drafts, 'a' | 's' | 'x') => {
                let Some(draft) = self.selected_draft().cloned() else {
                    return;
                };
                match (c, draft.status) {
                    ('a', DraftStatus::Pending | DraftStatus::Failed) => Pending::Approve(draft),
                    ('s', DraftStatus::Approved) => Pending::Send(draft),
                    ('s', _) => return self.error("Only an approved draft can be sent; approve it first (a)."),
                    ('x', DraftStatus::Pending | DraftStatus::Approved | DraftStatus::Failed) => Pending::Reject(draft),
                    (_, status) => return self.error(format!("This draft is {status}; nothing to do.")),
                }
            }
            (Tab::Runs, 'c' | 'r') => {
                let Some(run) = self.selected_run().cloned() else {
                    return;
                };
                match c {
                    'c' if run.state.is_terminal() => return self.error(format!("This run is already {}.", run.state)),
                    'c' => Pending::Cancel(run),
                    _ if matches!(run.state, RunState::Blocked | RunState::Paused) => Pending::Requeue(run),
                    _ => {
                        return self
                            .error("Only a blocked or paused run can be requeued; start a new run for a failed one.");
                    }
                }
            }
            _ => return,
        };
        self.pending = Some(pending);
    }
}

fn short(id: &str) -> &str {
    &id[id.len().saturating_sub(8)..]
}

fn state_style(state: RunState) -> Style {
    match state {
        RunState::Completed => Style::new().fg(Color::Green),
        RunState::Failed | RunState::Cancelled => Style::new().fg(Color::Red),
        RunState::Blocked | RunState::Paused => Style::new().fg(Color::Yellow),
        RunState::Queued => Style::new().fg(Color::Gray),
        _ => Style::new().fg(Color::Cyan),
    }
}

fn draft_style(status: DraftStatus) -> Style {
    match status {
        DraftStatus::Pending => Style::new().fg(Color::Yellow),
        DraftStatus::Approved => Style::new().fg(Color::Cyan),
        DraftStatus::Sent => Style::new().fg(Color::Green),
        _ => Style::new().fg(Color::Red),
    }
}

pub fn render(frame: &mut Frame, app: &mut App) {
    let [top, body, help] =
        Layout::vertical([Constraint::Length(3), Constraint::Min(3), Constraint::Length(1)]).areas(frame.area());

    let pending_count = app.drafts.iter().filter(|d| d.status == DraftStatus::Pending).count();
    let tabs = Tabs::new(vec![
        Line::from(format!(" Runs ({}) ", app.runs.len())),
        Line::from(format!(" Drafts ({pending_count} pending) ")),
    ])
    .select(if app.tab == Tab::Runs { 0 } else { 1 })
    .highlight_style(Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED))
    .block(Block::new().borders(Borders::BOTTOM).title(Line::from(vec![
        " Ronin ".bold(),
        Span::raw(format!("· send: {} · you: {} ", app.send_policy, app.actor)),
    ])));
    frame.render_widget(tabs, top);

    let (list_area, detail_area) = if app.detail {
        let [a, b] = Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(body);
        (a, Some(b))
    } else {
        (body, None)
    };

    match app.tab {
        Tab::Runs => {
            let rows = app.runs.iter().map(|r| {
                Row::new(vec![
                    Cell::from(short(&r.id.to_string()).to_string()),
                    Cell::from(r.task_key.clone()),
                    Cell::from(format!("{}{}", r.mode, if r.dry_run { " (dry)" } else { "" })),
                    Cell::from(r.state.to_string()).style(state_style(r.state)),
                    Cell::from(format!("${:.4}", r.usage.cost.dollars())),
                    Cell::from(r.updated_at.format("%m-%d %H:%M:%S").to_string()),
                ])
            });
            let table = Table::new(
                rows,
                [
                    Constraint::Length(9),
                    Constraint::Length(14),
                    Constraint::Length(22),
                    Constraint::Length(11),
                    Constraint::Length(10),
                    Constraint::Min(14),
                ],
            )
            .header(Row::new(vec!["id", "task", "mode", "state", "cost", "updated"]).bold())
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
            .block(Block::bordered().title(" Runs "));
            frame.render_stateful_widget(table, list_area, &mut app.runs_state);
            if let (Some(area), Some(run)) = (detail_area, app.selected_run()) {
                let mut lines = vec![
                    Line::from(format!(
                        "{} · {} · {} · attempt {}",
                        run.id, run.task_key, run.mode, run.attempt
                    )),
                    Line::from(format!(
                        "lane {} · tokens {} · llm calls {} · steps {}",
                        run.lane,
                        run.usage.prompt_tokens + run.usage.completion_tokens,
                        run.usage.llm_calls,
                        run.usage.steps
                    )),
                    Line::default(),
                ];
                let text = run
                    .summary
                    .as_deref()
                    .or(run.error.as_deref())
                    .unwrap_or("(no summary yet)");
                lines.extend(Text::raw(text.to_string()).lines);
                frame.render_widget(
                    Paragraph::new(lines)
                        .wrap(Wrap { trim: false })
                        .block(Block::bordered().title(" Run ")),
                    area,
                );
            }
        }
        Tab::Drafts => {
            let rows = app.drafts.iter().map(|d| {
                Row::new(vec![
                    Cell::from(short(&d.id.to_string()).to_string()),
                    Cell::from(d.status.to_string()).style(draft_style(d.status)),
                    Cell::from(format!("{}:{}", d.target.channel, d.target.address)),
                    Cell::from(
                        d.subject
                            .clone()
                            .unwrap_or_else(|| d.body.lines().next().unwrap_or("").to_string()),
                    ),
                ])
            });
            let table = Table::new(
                rows,
                [
                    Constraint::Length(9),
                    Constraint::Length(9),
                    Constraint::Length(24),
                    Constraint::Min(10),
                ],
            )
            .header(Row::new(vec!["id", "status", "to", "subject"]).bold())
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
            .block(Block::bordered().title(" Drafts: nothing leaves until a human approves "));
            frame.render_stateful_widget(table, list_area, &mut app.drafts_state);
            if let (Some(area), Some(draft)) = (detail_area, app.selected_draft()) {
                let mut lines = vec![
                    Line::from(format!(
                        "{} → {}:{}",
                        draft.id, draft.target.channel, draft.target.address
                    )),
                    Line::from(match (&draft.approval, &draft.error) {
                        (Some(a), _) => format!("approved by {}", a.principal),
                        (None, Some(e)) => format!("last error: {e}"),
                        (None, None) => "not approved".into(),
                    }),
                    Line::default(),
                ];
                if let Some(subject) = &draft.subject {
                    lines.push(Line::from(subject.clone().bold()));
                }
                lines.extend(Text::raw(draft.body.clone()).lines);
                frame.render_widget(
                    Paragraph::new(lines)
                        .wrap(Wrap { trim: false })
                        .block(Block::bordered().title(" Draft ")),
                    area,
                );
            }
        }
    }

    let footer = match &app.message {
        Some((text, true)) => Line::from(text.clone().red()),
        Some((text, false)) => Line::from(text.clone().green()),
        None => Line::from(match app.tab {
            Tab::Runs => "Tab drafts · ↑↓ select · Enter details · c cancel · r requeue · g refresh · q quit",
            Tab::Drafts => "Tab runs · ↑↓ select · Enter details · a approve · s send · x reject · g refresh · q quit",
        })
        .dim(),
    };
    frame.render_widget(Paragraph::new(footer), help);

    if let Some(pending) = &app.pending {
        let area = centered(frame.area(), 64, 5);
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(pending.question()),
                Line::default(),
                Line::from("y = yes · any other key = no".dim()),
            ])
            .wrap(Wrap { trim: true })
            .block(
                Block::bordered()
                    .title(" Confirm ")
                    .border_style(Style::new().fg(Color::Yellow)),
            ),
            area,
        );
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// Loads what the screen shows.
pub async fn load(app: &mut App, scheduler: &Scheduler) -> Result<()> {
    let store = &scheduler.services().store;
    let runs = store.list_runs(&RunFilter::default()).await?;
    let drafts = store
        .list_drafts(&DraftFilter {
            limit: Some(500),
            ..DraftFilter::default()
        })
        .await?;
    app.set_data(runs, drafts);
    Ok(())
}

/// Carries out a confirmed decision.
pub async fn apply(app: &mut App, scheduler: &Scheduler, decision: Pending) {
    let services = scheduler.services();
    let human = || Actor::Human { id: app.actor.clone() };
    let result: Result<String> = match decision {
        Pending::Approve(d) => services
            .approve_draft(d.id, Approval::human(app.actor.clone(), None))
            .await
            .map(|_| "Approved. Press s to send it.".into()),
        Pending::Send(d) => services.send_draft(d.id, human()).await.map(|sent| match sent.receipt {
            Some(r) => format!("Sent: {}", r.url.unwrap_or(r.external_id)),
            None => "Sent.".into(),
        }),
        Pending::Reject(d) => services
            .reject_draft(d.id, &app.actor, None)
            .await
            .map(|_| "Rejected.".into()),
        Pending::Cancel(r) => scheduler.cancel(r.id).await.map(|s| format!("Run is now {s}.")),
        Pending::Requeue(r) => scheduler
            .requeue(r.id, "requeued from the TUI")
            .await
            .map(|_| "Requeued.".into()),
    };
    match result {
        Ok(text) => app.info(text),
        Err(e) => app.error(services.redactor.scrub(&e.to_string())),
    }
}

/// Runs the TUI until the user quits. Takes over the terminal and restores it on exit or panic.
pub async fn run(scheduler: Arc<Scheduler>, config: TuiConfig) -> Result<()> {
    let policy = scheduler.services().gate.config().mode.to_string();
    let mut app = App::new(config.actor.clone(), policy);
    load(&mut app, &scheduler).await?;
    let mut terminal = ratatui::try_init()?;
    let outcome = event_loop(&mut terminal, &mut app, &scheduler, config.refresh).await;
    ratatui::restore();
    outcome
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    scheduler: &Scheduler,
    refresh: Duration,
) -> Result<()> {
    let mut last_load = Instant::now();
    while !app.quit {
        terminal.draw(|frame| render(frame, app))?;
        let polled = tokio::task::spawn_blocking(|| -> std::io::Result<Option<Event>> {
            if event::poll(Duration::from_millis(200))? {
                event::read().map(Some)
            } else {
                Ok(None)
            }
        })
        .await
        .map_err(|e| RoninError::Other(format!("input thread: {e}")))??;
        if let Some(Event::Key(key)) = polled {
            if key.kind == KeyEventKind::Press && app.pending.is_none() && key.code == KeyCode::Char('g') {
                app.message = None;
                last_load = Instant::now() - refresh;
            } else if let Some(decision) = app.on_key(key) {
                apply(app, scheduler, decision).await;
                last_load = Instant::now() - refresh;
            }
        }
        if last_load.elapsed() >= refresh {
            if let Err(e) = load(app, scheduler).await {
                app.error(format!("refresh failed: {e}"));
            }
            last_load = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyEventState;
    use ronin_core::budget::Budget;
    use ronin_core::draft::{ChannelKind, DraftTarget};
    use ronin_core::mock::{MockKit, sample_task};
    use ronin_core::mode::ModeKind;
    use ronin_core::traits::store::{DraftStore, RunStore};
    use ronin_scheduler::SchedulerConfig;

    use super::*;

    fn key(c: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(110, 24)).unwrap();
        terminal.draw(|f| render(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[tokio::test]
    async fn approve_then_send_needs_two_confirmed_decisions() {
        let kit = MockKit::new();
        let scheduler = Scheduler::new(
            Arc::new(kit.services()),
            Arc::new(ronin_modes::mode_for),
            SchedulerConfig::default(),
        );
        let task = sample_task("PROJ-42", "Add login rate limit");
        let run = Run::new(&task, ModeKind::StatusReporter, Budget::default());
        kit.store.insert_run(&run).await.unwrap();
        let draft = Draft::new(
            DraftTarget::new(ChannelKind::Slack, "#eng"),
            Some("PROJ-42 status".into()),
            "All green",
        );
        kit.store.put_draft(&draft).await.unwrap();

        let mut app = App::new("alice", "draft_only");
        load(&mut app, &scheduler).await.unwrap();
        let text = screen(&mut app);
        assert!(text.contains("Drafts (1 pending)"), "{text}");
        assert!(text.contains("PROJ-42 status"), "{text}");

        // `s` on a pending draft is refused; `a` asks; anything but `y` backs out.
        assert!(app.on_key(key('s')).is_none());
        assert!(app.message.as_ref().unwrap().1);
        assert!(app.on_key(key('a')).is_none());
        assert!(screen(&mut app).contains("Approve the draft to slack:#eng?"));
        assert!(app.on_key(key('n')).is_none());
        assert_eq!(
            kit.store.get_draft(draft.id).await.unwrap().status,
            DraftStatus::Pending
        );

        app.on_key(key('a'));
        let decision = app.on_key(key('y')).unwrap();
        apply(&mut app, &scheduler, decision).await;
        load(&mut app, &scheduler).await.unwrap();
        assert_eq!(app.selected_draft().unwrap().status, DraftStatus::Approved);
        assert!(kit.slack.sent().is_empty(), "approval alone sends nothing");

        app.on_key(key('s'));
        let decision = app.on_key(key('y')).unwrap();
        apply(&mut app, &scheduler, decision).await;
        assert_eq!(kit.slack.sent().len(), 1);
        assert!(app.message.as_ref().unwrap().0.starts_with("Sent"), "{:?}", app.message);

        // Runs tab: cancel the queued run.
        app.on_key(KeyEvent::from(KeyCode::Tab));
        assert!(screen(&mut app).contains("PROJ-42"));
        app.on_key(key('c'));
        let decision = app.on_key(key('y')).unwrap();
        apply(&mut app, &scheduler, decision).await;
        assert_eq!(kit.store.get_run(run.id).await.unwrap().state, RunState::Cancelled);
        app.on_key(key('q'));
        assert!(app.quit);
    }
}
