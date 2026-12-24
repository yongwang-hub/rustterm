use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, Processor as AnsiProcessor};

use crate::error::{AppError, AppResult};
use crate::model::{TerminalSize, TerminalSnapshot};
use crate::terminal::render::snapshot;

pub const SCROLLBACK_LINES: usize = 10_000;

#[derive(Clone, Default)]
struct TerminalEvents {
    title: Arc<Mutex<Option<String>>>,
    pty_writes: Arc<Mutex<Vec<u8>>>,
}

impl EventListener for TerminalEvents {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(title) => {
                if let Ok(mut current) = self.title.lock() {
                    *current = Some(title);
                }
            }
            Event::ResetTitle => {
                if let Ok(mut current) = self.title.lock() {
                    *current = None;
                }
            }
            Event::PtyWrite(text) => {
                if let Ok(mut writes) = self.pty_writes.lock() {
                    writes.extend_from_slice(text.as_bytes());
                }
            }
            _ => {}
        }
    }
}

struct GridSize {
    columns: usize,
    screen_lines: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

pub struct TerminalEmulator {
    term: Term<TerminalEvents>,
    processor: AnsiProcessor,
    size: TerminalSize,
    events: TerminalEvents,
    title: String,
}

impl TerminalEmulator {
    pub fn new(mut size: TerminalSize) -> AppResult<Self> {
        size = size.normalized();
        if size.columns == 0 || size.rows == 0 {
            return Err(AppError::Terminal("终端尺寸不能为零".into()));
        }

        let options = GridSize {
            columns: usize::from(size.columns),
            screen_lines: usize::from(size.rows),
        };
        let config = Config {
            scrolling_history: SCROLLBACK_LINES,
            ..Config::default()
        };
        let events = TerminalEvents::default();
        let term = Term::new(config, &options, events.clone());

        Ok(Self {
            term,
            processor: Processor::new(),
            size,
            events,
            title: String::new(),
        })
    }

    pub fn process(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.processor.advance(&mut self.term, bytes);
        if let Ok(mut title) = self.events.title.lock() {
            if let Some(title) = title.take() {
                self.title = title;
            }
        }
        match self.events.pty_writes.lock() {
            Ok(mut writes) if !writes.is_empty() => std::mem::take(&mut *writes),
            _ => Vec::new(),
        }
    }

    pub fn resize(&mut self, mut size: TerminalSize) -> bool {
        size = size.normalized();
        if size.columns == self.size.columns && size.rows == self.size.rows {
            self.size.cell_width = size.cell_width;
            self.size.cell_height = size.cell_height;
            return false;
        }

        let options = GridSize {
            columns: usize::from(size.columns),
            screen_lines: usize::from(size.rows),
        };
        self.term.resize(options);
        self.size = size;
        true
    }

    pub fn scroll_lines(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    pub fn scroll_to_bottom(&mut self) -> bool {
        let was_scrolled = self.term.grid().display_offset() > 0;
        if was_scrolled {
            self.term.scroll_display(Scroll::Bottom);
        }
        was_scrolled
    }

    pub fn snapshot(&self) -> TerminalSnapshot {
        snapshot(&self.term, self.size, &self.title)
    }

    pub fn title(&self) -> &str {
        &self.title
    }
}
