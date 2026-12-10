//! In-memory mirror of MCP SSH commands. The agent's result buffers are separate.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::Point;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Config, RenderableCursor, Term};
use alacritty_terminal::vte::ansi::Processor;
use chrono::{DateTime, Utc};
use tokio::sync::watch;

use super::exec::DesktopControl;

pub const PTY_COLS: usize = 120;
pub const PTY_ROWS: usize = 40;
const TEXT_LIMIT: usize = 128 * 1024;
const COMPLETED_LIMIT: usize = 20;

#[derive(Clone, Default)]
pub struct ObservationLog {
    state: Arc<Mutex<Log>>,
    changed: watch::Sender<u64>,
}

#[derive(Default)]
struct Log {
    disabled: bool,
    runs: Vec<Arc<Observation>>,
    completed: VecDeque<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservedHost {
    pub id: String,
    pub name: String,
    pub target: String,
}

pub struct Observation {
    pub id: String,
    pub host: ObservedHost,
    pub command: String,
    pub started_at: DateTime<Utc>,
    state: Mutex<ObservedState>,
}

#[derive(Clone)]
pub enum CommandPhase {
    Connecting,
    Running,
    Finished(u32),
    Signaled(String),
    Failed(String),
    TimedOut(String),
    Stopped,
}

impl CommandPhase {
    pub fn active(&self) -> bool {
        matches!(self, Self::Connecting | Self::Running)
    }
}

struct ObservedState {
    phase: CommandPhase,
    output: Option<Output>,
    stdin_writes: usize,
    stdin_closed: bool,
    control: Option<DesktopControl>,
    desktop_inputs: usize,
    interrupts_sent: usize,
    revision: u64,
}

enum Output {
    Text(TextTail),
    Pty(Box<Pty>),
}

pub struct ObservationSnapshot {
    pub revision: u64,
    pub phase: CommandPhase,
    pub output: ObservationOutput,
    pub stdin_writes: usize,
    pub stdin_closed: bool,
    pub can_interrupt: bool,
    pub can_send_input: bool,
    pub desktop_inputs: usize,
    pub interrupts_sent: usize,
}

pub enum ObservationOutput {
    Text { bytes: Vec<u8>, truncated: bool },
    Pty(Arc<PtyFrame>),
}

pub struct PtyFrame {
    pub cells: Vec<(Point, Cell)>,
    pub colors: Colors,
    pub cursor: RenderableCursor,
}

impl PtyFrame {
    /// Copies the visible grid, including combining marks and spaces between columns.
    pub fn text(&self) -> String {
        let mut rows = vec![String::new(); PTY_ROWS];
        for (point, cell) in &self.cells {
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let Some(row) = rows.get_mut(point.line.0 as usize) else {
                continue;
            };
            if cell.flags.contains(Flags::HIDDEN) {
                row.push(' ');
                if cell.flags.contains(Flags::WIDE_CHAR) {
                    row.push(' ');
                }
            } else {
                row.push(cell.c);
                row.extend(cell.zerowidth().into_iter().flatten());
            }
        }
        rows.iter()
            .map(|row| row.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_string()
    }
}

impl ObservationLog {
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        let mut log = self.state.lock().unwrap();
        if enabled {
            log.disabled = false;
        } else if !log.disabled {
            log.disabled = true;
            for run in log.runs.drain(..) {
                let mut state = run.state.lock().unwrap();
                state.output = None;
                state.control = None;
                state.revision += 1;
            }
            log.completed.clear();
            // A receiver can miss intermediate notifications after a quick off/on.
            self.changed.send_modify(|generation| *generation += 1);
        }
    }

    pub fn runs(&self) -> Vec<Arc<Observation>> {
        self.state.lock().unwrap().runs.clone()
    }

    pub(crate) fn tab_runs(&self) -> (u64, Vec<Arc<Observation>>) {
        let log = self.state.lock().unwrap();
        (*self.changed.borrow(), log.runs.clone())
    }

    pub(crate) fn control(&self, id: &str) -> Result<DesktopControl, String> {
        let run = self
            .state
            .lock()
            .unwrap()
            .runs
            .iter()
            .find(|run| run.id == id)
            .cloned();
        run.and_then(|run| run.state.lock().unwrap().control.clone())
            .ok_or_else(|| "The command is no longer accepting controls".to_string())
    }

    pub fn start(&self, id: String, host: ObservedHost, command: &str, tty: bool) -> Observing {
        let mut log = self.state.lock().unwrap();
        if log.disabled {
            return Observing {
                log: self.clone(),
                run: None,
            };
        }
        let run = Arc::new(Observation {
            id,
            host,
            command: command.to_string(),
            started_at: Utc::now(),
            state: Mutex::new(ObservedState {
                phase: CommandPhase::Connecting,
                output: Some(if tty {
                    Output::Pty(Box::new(Pty::new()))
                } else {
                    Output::Text(TextTail::default())
                }),
                stdin_writes: 0,
                stdin_closed: false,
                control: None,
                desktop_inputs: 0,
                interrupts_sent: 0,
                revision: 0,
            }),
        });
        log.runs.push(run.clone());
        self.changed.send_modify(|_| {});
        Observing {
            log: self.clone(),
            run: Some(run),
        }
    }

    fn completed(&self, run: &Arc<Observation>) {
        let mut state = self.state.lock().unwrap();
        if !state.runs.iter().any(|entry| Arc::ptr_eq(entry, run)) {
            return;
        }
        state.completed.push_back(run.id.clone());
        if state.completed.len() > COMPLETED_LIMIT {
            if let Some(oldest) = state.completed.pop_front() {
                state.runs.retain(|run| run.id != oldest);
            }
        }
        self.changed.send_modify(|_| {});
    }
}

impl Observation {
    pub fn phase(&self) -> CommandPhase {
        self.state.lock().unwrap().phase.clone()
    }

    pub fn snapshot(&self, since: Option<u64>) -> Option<ObservationSnapshot> {
        let mut state = self.state.lock().unwrap();
        if let Some(Output::Pty(pty)) = &mut state.output {
            if pty.flush_expired() {
                state.revision += 1;
            }
        }
        if since == Some(state.revision) {
            return None;
        }
        let output = match &state.output {
            Some(Output::Text(output)) => ObservationOutput::Text {
                bytes: output.bytes.iter().copied().collect(),
                truncated: output.truncated,
            },
            Some(Output::Pty(pty)) => ObservationOutput::Pty(Arc::new(pty.frame())),
            None => ObservationOutput::Text {
                bytes: Vec::new(),
                truncated: false,
            },
        };
        Some(ObservationSnapshot {
            revision: state.revision,
            phase: state.phase.clone(),
            output,
            stdin_writes: state.stdin_writes,
            stdin_closed: state.stdin_closed,
            can_interrupt: state.control.is_some(),
            can_send_input: !state.stdin_closed
                && state
                    .control
                    .as_ref()
                    .is_some_and(DesktopControl::has_input),
            desktop_inputs: state.desktop_inputs,
            interrupts_sent: state.interrupts_sent,
        })
    }
}

/// Owned by the SSH execution future or its background reader task.
pub struct Observing {
    log: ObservationLog,
    run: Option<Arc<Observation>>,
}

impl Observing {
    pub(crate) fn id(&self) -> Option<&str> {
        self.run.as_ref().map(|run| run.id.as_str())
    }

    fn state(&self) -> Option<MutexGuard<'_, ObservedState>> {
        let state = self.run.as_ref()?.state.lock().unwrap();
        state.output.is_some().then_some(state)
    }

    pub fn running(&self) {
        self.mark_running(None);
    }

    pub(super) fn enable_controls(&self, control: DesktopControl) {
        self.mark_running(Some(control));
    }

    fn mark_running(&self, control: Option<DesktopControl>) {
        let Some(mut state) = self.state() else {
            return;
        };
        state.phase = CommandPhase::Running;
        state.control = control;
        state.revision += 1;
        self.log.changed.send_modify(|_| {});
    }

    pub(super) fn disable_controls(&self) {
        if let Some(mut state) = self.state() {
            if state.control.take().is_some() {
                state.revision += 1;
            }
        }
    }

    pub(super) fn accepts_controls(&self) -> bool {
        self.state().is_some_and(|state| state.control.is_some())
    }

    pub(super) fn desktop_input_sent(&self) {
        if let Some(mut state) = self.state() {
            state.desktop_inputs += 1;
            state.revision += 1;
        }
    }

    pub(super) fn interrupt_sent(&self) {
        if let Some(mut state) = self.state() {
            state.interrupts_sent += 1;
            state.revision += 1;
        }
    }

    pub fn data(&self, bytes: &[u8]) {
        let Some(mut state) = self.state() else {
            return;
        };
        match &mut state.output {
            Some(Output::Text(output)) => output.append(bytes),
            Some(Output::Pty(pty)) => pty.parser.advance(&mut pty.term, bytes),
            None => return,
        }
        state.revision += 1;
    }

    pub fn input_sent(&self, eof: bool) {
        let Some(mut state) = self.state() else {
            return;
        };
        if eof {
            state.stdin_closed = true;
        } else {
            state.stdin_writes += 1;
        }
        state.revision += 1;
    }

    pub fn finish(&self, phase: CommandPhase) {
        let Some(run) = &self.run else { return };
        let Some(mut state) = self.state() else {
            return;
        };
        if !state.phase.active() {
            return;
        }
        if let Some(Output::Pty(pty)) = &mut state.output {
            pty.parser.stop_sync(&mut pty.term);
        }
        state.phase = phase;
        state.control = None;
        state.revision += 1;
        drop(state);
        self.log.completed(run);
    }
}

impl Drop for Observing {
    fn drop(&mut self) {
        self.finish(CommandPhase::Stopped);
    }
}

#[derive(Default)]
struct TextTail {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl TextTail {
    fn append(&mut self, bytes: &[u8]) {
        let excess = (self.bytes.len() + bytes.len()).saturating_sub(TEXT_LIMIT);
        self.truncated |= excess > 0;
        let remove = excess.min(self.bytes.len());
        self.bytes.drain(..remove);
        self.bytes.extend(&bytes[excess - remove..]);
    }
}

// The remote PTY already exists. Escape sequences may update the mirror's grid,
// but terminal replies, clipboard events and title changes have no destination.
struct Silent;

impl EventListener for Silent {
    fn send_event(&self, _: Event) {}
}

impl Dimensions for Silent {
    fn total_lines(&self) -> usize {
        PTY_ROWS
    }
    fn screen_lines(&self) -> usize {
        PTY_ROWS
    }
    fn columns(&self) -> usize {
        PTY_COLS
    }
}

struct Pty {
    term: Term<Silent>,
    parser: Processor,
}

impl Pty {
    fn new() -> Self {
        let config = Config {
            scrolling_history: 0,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &Silent, Silent),
            parser: Processor::new(),
        }
    }

    fn flush_expired(&mut self) -> bool {
        if self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            self.parser.stop_sync(&mut self.term);
            return true;
        }
        false
    }

    fn frame(&self) -> PtyFrame {
        let content = self.term.renderable_content();
        PtyFrame {
            cells: content
                .display_iter
                .map(|cell| (cell.point, cell.cell.clone()))
                .collect(),
            colors: *content.colors,
            cursor: content.cursor,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(log: &ObservationLog, id: &str, tty: bool) -> Observing {
        log.start(
            id.into(),
            ObservedHost {
                id: "host".into(),
                name: "Host".into(),
                target: "user@host:22".into(),
            },
            "command",
            tty,
        )
    }

    #[test]
    fn keeps_bounded_transcripts_and_active_runs() {
        let log = ObservationLog::default();
        let active = start(&log, "active", false);
        active.running();
        active.data(&vec![b'x'; TEXT_LIMIT + 8]);
        active.data(b"tail");
        active.data(b"error");
        let run = log.runs().pop().unwrap();
        let snapshot = run.snapshot(None).unwrap();
        assert!(run.snapshot(Some(snapshot.revision)).is_none());
        let ObservationOutput::Text { bytes, truncated } = snapshot.output else {
            panic!("expected text output");
        };
        assert_eq!(bytes.len(), TEXT_LIMIT);
        assert!(bytes.ends_with(b"tailerror") && truncated);
        for i in 0..=COMPLETED_LIMIT {
            start(&log, &i.to_string(), false).finish(CommandPhase::Finished(0));
        }
        let runs = log.runs();
        assert_eq!(runs.len(), COMPLETED_LIMIT + 1);
        assert_eq!(runs[0].id, "active");
        assert_eq!(runs[1].id, "1");
        drop(active);
        assert!(matches!(run.phase(), CommandPhase::Stopped));
    }

    #[test]
    fn pty_keeps_current_screen_across_chunks_and_late_views() {
        let log = ObservationLog::default();
        let observing = start(&log, "screen", true);
        observing.running();
        observing.data(b"shell\x1b[?10");
        observing.data(b"49h\x1b[3;6Hfirst\x1b[3;");
        observing.data(b"6H\x1b[31mframe\x1b[0m");
        observing.data(b"\x1b]52;c;YQ==\x07\x1b[6n");
        let run = log.runs().pop().unwrap();
        let ObservationOutput::Pty(frame) = run.snapshot(None).unwrap().output else {
            panic!("expected PTY");
        };
        let line: String = frame
            .cells
            .iter()
            .filter(|(point, _)| point.line.0 == 2)
            .map(|(_, cell)| cell.c)
            .collect();
        assert_eq!(line.trim(), "frame");
        assert_eq!(frame.cells.len(), PTY_COLS * PTY_ROWS);
        assert_eq!(frame.text(), "\n\n     frame");
        observing.data(b"\x1b[?1049l");
        let ObservationOutput::Pty(frame) = run.snapshot(None).unwrap().output else {
            panic!("expected PTY");
        };
        assert_eq!(
            frame
                .cells
                .iter()
                .take(5)
                .map(|(_, cell)| cell.c)
                .collect::<String>(),
            "shell"
        );
    }
}
