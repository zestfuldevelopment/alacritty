//! Portable terminal state between complete parser inputs.

use std::error::Error;
use std::fmt;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::grid::{Cursor, Dimensions, Grid};
use crate::index::{Line, Point};
use crate::selection::Selection;
use crate::term::cell::Cell;
use crate::term::color::{self, Colors};
use crate::term::{
    ColorScheme, KEYBOARD_MODE_STACK_MAX_DEPTH, TITLE_STACK_MAX_DEPTH, TabStops, Term,
    TermDamageState, TermMode,
};
use crate::vi_mode::ViModeCursor;
use crate::vte::ansi::{CharsetIndex, CursorStyle, KeyboardModes, Rgb};

/// Serializable state of a terminal's retained buffers, modes, and cursor
/// configuration. The destination provides its embedder configuration and
/// event listener. A caller also saves the parser state at the same boundary.
#[derive(Serialize, Deserialize)]
pub struct TermCheckpoint {
    version: u16,
    active: GridCheckpoint,
    inactive: GridCheckpoint,
    active_charset: CharsetIndex,
    tabs: Vec<bool>,
    mode: u32,
    scroll_region: Range<Line>,
    colors: Vec<Option<Rgb>>,
    cursor_style: Option<CursorStyle>,
    title: Option<String>,
    title_stack: Vec<Option<String>>,
    keyboard_mode_stack: Vec<u8>,
    inactive_keyboard_mode_stack: Vec<u8>,
    selection: Option<Selection>,
    vi_cursor: Point,
    focused: bool,
    color_scheme: Option<ColorScheme>,
    color_scheme_reports: bool,
    sgr_pixel_mouse: bool,
}

const VERSION: u16 = 1;

/// Reasons a terminal checkpoint could not be captured or restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointError {
    PendingEvents,
    UnsupportedVersion(u16),
    InvalidGrid,
    InvalidState,
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PendingEvents => f.write_str("terminal events must be drained before checkpoint"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported terminal checkpoint {version}")
            },
            Self::InvalidGrid => f.write_str("invalid terminal checkpoint grid"),
            Self::InvalidState => f.write_str("invalid terminal checkpoint state"),
        }
    }
}

impl Error for CheckpointError {}

#[derive(Serialize, Deserialize)]
struct GridCheckpoint {
    grid: Grid<Cell>,
    // Ref-test serialization of Grid skips the cursors.
    cursor: Cursor<Cell>,
    saved_cursor: Cursor<Cell>,
}

impl GridCheckpoint {
    fn capture(source: &Grid<Cell>) -> Self {
        let mut grid = source.clone();
        // The ring buffer retains invisible allocation after clearing history.
        // Export only rows that are still part of the terminal.
        grid.truncate();
        Self { grid, cursor: source.cursor.clone(), saved_cursor: source.saved_cursor.clone() }
    }

    fn restore(self, grow_keeps_history: bool) -> Result<Grid<Cell>, CheckpointError> {
        let mut grid = self.grid;
        grid.cursor = self.cursor;
        grid.saved_cursor = self.saved_cursor;
        grid.grow_keeps_history = grow_keeps_history;
        if !grid.valid_checkpoint() {
            return Err(CheckpointError::InvalidGrid);
        }
        Ok(grid)
    }
}

impl<T> Term<T> {
    /// Capture terminal state after the host has drained the outstanding
    /// graphics and OSC messages.
    pub fn checkpoint(&self) -> Result<TermCheckpoint, CheckpointError> {
        if !self.graphics_events.is_empty() || !self.osc_output.is_empty() {
            return Err(CheckpointError::PendingEvents);
        }

        let modes = |stack: &[KeyboardModes]| stack.iter().map(|mode| mode.bits()).collect();
        Ok(TermCheckpoint {
            version: VERSION,
            active: GridCheckpoint::capture(&self.grid),
            inactive: GridCheckpoint::capture(&self.inactive_grid),
            active_charset: self.active_charset,
            tabs: self.tabs.tabs.clone(),
            mode: self.mode.bits(),
            scroll_region: self.scroll_region.clone(),
            colors: (0..color::COUNT).map(|index| self.colors[index]).collect(),
            cursor_style: self.cursor_style,
            title: self.title.clone(),
            title_stack: self.title_stack.clone(),
            keyboard_mode_stack: modes(&self.keyboard_mode_stack),
            inactive_keyboard_mode_stack: modes(&self.inactive_keyboard_mode_stack),
            selection: self.selection.clone(),
            vi_cursor: self.vi_mode_cursor.point,
            focused: self.is_focused,
            color_scheme: self.color_scheme,
            color_scheme_reports: self.color_scheme_reports,
            sgr_pixel_mouse: self.sgr_pixel_mouse,
        })
    }

    /// Replace terminal state from a validated checkpoint and owe a full
    /// repaint. Keep the listener and host configuration of this terminal.
    pub fn restore_checkpoint(&mut self, state: TermCheckpoint) -> Result<(), CheckpointError> {
        if state.version != VERSION {
            return Err(CheckpointError::UnsupportedVersion(state.version));
        }

        let active = state.active.restore(self.config.grow_keeps_history)?;
        let inactive = state.inactive.restore(self.config.grow_keeps_history)?;
        let lines = active.screen_lines();
        let columns = active.columns();
        let mode = TermMode::from_bits_retain(state.mode);
        let valid_vi_cursor = !mode.contains(TermMode::VI)
            || (state.vi_cursor.column.0 < columns
                && (-(active.history_size() as i32)..lines as i32)
                    .contains(&state.vi_cursor.line.0));
        if inactive.screen_lines() != lines
            || inactive.columns() != columns
            || state.tabs.len() != columns
            || state.colors.len() != color::COUNT
            || state.title_stack.len() > TITLE_STACK_MAX_DEPTH
            || !(0..=lines as i32).contains(&state.scroll_region.start.0)
            || !(0..=lines as i32).contains(&state.scroll_region.end.0)
            || !valid_vi_cursor
        {
            return Err(CheckpointError::InvalidState);
        }
        let decode = |stack: Vec<u8>| {
            if stack.len() > KEYBOARD_MODE_STACK_MAX_DEPTH {
                return Err(CheckpointError::InvalidState);
            }
            stack
                .into_iter()
                .map(KeyboardModes::from_bits)
                .collect::<Option<Vec<_>>>()
                .ok_or(CheckpointError::InvalidState)
        };
        let keyboard_mode_stack = decode(state.keyboard_mode_stack)?;
        let inactive_keyboard_mode_stack = decode(state.inactive_keyboard_mode_stack)?;

        self.grid = active;
        self.inactive_grid = inactive;
        self.active_charset = state.active_charset;
        self.tabs = TabStops { tabs: state.tabs };
        self.mode = mode;
        // Earlier versions could be left with an empty region, and wrote it
        // into their checkpoints.
        self.scroll_region = if state.scroll_region.is_empty() {
            Line(0)..Line(lines as i32)
        } else {
            state.scroll_region
        };
        let mut colors = Colors::default();
        for (index, color) in state.colors.into_iter().enumerate() {
            colors[index] = color;
        }
        self.colors = colors;
        self.cursor_style = state.cursor_style;
        self.title = state.title;
        self.title_stack = state.title_stack;
        self.keyboard_mode_stack = keyboard_mode_stack;
        self.inactive_keyboard_mode_stack = inactive_keyboard_mode_stack;
        self.selection = state.selection;
        self.vi_mode_cursor = ViModeCursor::new(state.vi_cursor);
        self.is_focused = state.focused;
        self.color_scheme = state.color_scheme;
        self.color_scheme_reports = state.color_scheme_reports;
        self.sgr_pixel_mouse = state.sgr_pixel_mouse;
        self.graphics_events.clear();
        self.osc_output.clear();
        self.queued_title_count = 0;
        self.osc_output_lost_title = false;
        self.damage = TermDamageState::new(columns, lines);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::VoidListener;
    use crate::term::{Config, test::TermSize};
    use crate::vte::ansi::Processor;

    fn terminal() -> Term<VoidListener> {
        Term::new(Config::default(), &TermSize::new(12, 3), VoidListener)
    }

    fn encode(term: &mut Term<VoidListener>) -> Vec<u8> {
        term.take_graphics_events();
        term.take_osc_output();
        serde_json::to_vec(&term.checkpoint().unwrap()).unwrap()
    }

    #[test]
    fn restores_both_screens_history_modes_and_saved_cursor() {
        let mut original = terminal();
        let mut old_parser = Processor::<crate::vte::ansi::StdSyncHandler>::new();
        old_parser.advance(&mut original, b"row1\r\nrow2\r\nrow3\r\nrow4\x1b7");
        old_parser.advance(&mut original, b"\x1b[?1h\x1b[?2004h\x1b[?1049halternate\x1b7");
        assert!(original.mode.contains(TermMode::ALT_SCREEN));
        assert!(original.inactive_grid.history_size() > 0);

        let bytes = encode(&mut original);
        let mut candidate = terminal();
        candidate.restore_checkpoint(serde_json::from_slice(&bytes).unwrap()).unwrap();
        assert_eq!(encode(&mut candidate), bytes);

        let mut new_parser = Processor::<crate::vte::ansi::StdSyncHandler>::new();
        let next = b"\x1b[?1049l\x1b8!";
        old_parser.advance(&mut original, next);
        new_parser.advance(&mut candidate, next);
        assert!(!candidate.mode.contains(TermMode::ALT_SCREEN));
        assert_eq!(encode(&mut candidate), encode(&mut original));
    }

    #[test]
    fn checkpoint_omits_cleared_rows_from_the_storage_cache() {
        let mut term = terminal();
        let mut parser = Processor::<crate::vte::ansi::StdSyncHandler>::new();
        parser.advance(&mut term, "☃\r\nabc\r\ndef\r\nghi".as_bytes());
        assert!(String::from_utf8(encode(&mut term)).unwrap().contains('☃'));
        parser.advance(&mut term, b"\x1b[3J");
        assert_eq!(term.grid.history_size(), 0);
        assert!(!String::from_utf8(encode(&mut term)).unwrap().contains('☃'));
    }

    #[test]
    fn a_scroll_region_starting_below_the_screen_is_ignored() {
        let mut term = terminal();
        let mut parser = Processor::<crate::vte::ansi::StdSyncHandler>::new();
        parser.advance(&mut term, b"\x1b[2;3r\x1b[2;5H");
        let cursor = term.grid.cursor.point;

        parser.advance(&mut term, b"\x1b[4;9r");
        assert_eq!(term.scroll_region, Line(1)..Line(3));
        assert_eq!(term.grid.cursor.point, cursor);

        // One which starts on the last row is cut to that row, as before.
        parser.advance(&mut term, b"\x1b[3;9r");
        assert_eq!(term.scroll_region, Line(2)..Line(3));
    }

    #[test]
    fn an_empty_scroll_region_restores_as_the_full_screen() {
        let mut term = terminal();
        let mut incoming = term.checkpoint().unwrap();
        incoming.scroll_region = Line(3)..Line(3);
        term.restore_checkpoint(incoming).unwrap();
        assert_eq!(term.scroll_region, Line(0)..Line(3));
    }

    #[test]
    fn a_scroll_region_outside_the_screen_is_refused() {
        let mut term = terminal();
        for (start, end) in [(-1, 2), (0, 4), (4, 4), (0, -1)] {
            let mut incoming = term.checkpoint().unwrap();
            incoming.scroll_region = Line(start)..Line(end);
            assert_eq!(term.restore_checkpoint(incoming), Err(CheckpointError::InvalidState));
        }
    }

    #[test]
    fn an_invalid_checkpoint_leaves_the_terminal_as_it_was() {
        let mut term = terminal();
        let original = encode(&mut term);
        let mut incoming = term.checkpoint().unwrap();
        incoming.active.cursor.point.column.0 = 900;
        assert_eq!(term.restore_checkpoint(incoming), Err(CheckpointError::InvalidGrid));
        assert_eq!(encode(&mut term), original);
    }
}
