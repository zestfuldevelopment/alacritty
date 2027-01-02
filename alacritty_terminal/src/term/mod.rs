//! Exports the `Term` type which is a high-level API for the Grid.

use std::collections::VecDeque;
use std::ops::{Index, IndexMut, Range};
use std::sync::Arc;
use std::{cmp, mem, ptr, slice, str};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as Base64;
use bitflags::bitflags;
use log::{debug, trace};
use unicode_width::UnicodeWidthChar;

use crate::event::{Event, EventListener};
use crate::grid::{Dimensions, Grid, GridIterator, Scroll};
use crate::index::{self, Boundary, Column, Direction, Line, Point, Side};
use crate::selection::{Selection, SelectionRange, SelectionType};
use crate::term::cell::{Cell, Flags, LineLength};
use crate::term::color::Colors;
use crate::vi_mode::{ViModeCursor, ViMotion};
use crate::vte::ansi::{
    self, Attr, CharsetIndex, Color, CursorShape, CursorStyle, Handler, Hyperlink, KeyboardModes,
    KeyboardModesApplyBehavior, NamedColor, NamedMode, NamedPrivateMode, PrivateMode, Rgb,
    StandardCharset,
};

pub mod cell;
pub mod color;
pub mod search;

#[cfg(feature = "checkpoint")]
mod checkpoint;
#[cfg(feature = "checkpoint")]
pub use checkpoint::{CheckpointError, TermCheckpoint};

/// Minimum number of columns.
///
/// A minimum of 2 is necessary to hold fullwidth unicode characters.
pub const MIN_COLUMNS: usize = 2;

/// Minimum number of visible lines.
pub const MIN_SCREEN_LINES: usize = 1;

/// Max size of the window title stack.
const TITLE_STACK_MAX_DEPTH: usize = 4096;

/// Default semantic escape characters.
pub const SEMANTIC_ESCAPE_CHARS: &str = ",│`|:\"' ()[]{}<>\t";

/// Max size of the keyboard modes.
const KEYBOARD_MODE_STACK_MAX_DEPTH: usize = TITLE_STACK_MAX_DEPTH;

/// Default tab interval, corresponding to terminfo `it` value.
const INITIAL_TABSTOPS: usize = 8;

/// Maximum title changes recorded alongside unhandled OSCs.
const MAX_QUEUED_OSC_TITLES: usize = 128;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct TermMode: u32 {
        const NONE                    = 0;
        const SHOW_CURSOR             = 1;
        const APP_CURSOR              = 1 << 1;
        const APP_KEYPAD              = 1 << 2;
        const MOUSE_REPORT_CLICK      = 1 << 3;
        const BRACKETED_PASTE         = 1 << 4;
        const SGR_MOUSE               = 1 << 5;
        const MOUSE_MOTION            = 1 << 6;
        const LINE_WRAP               = 1 << 7;
        const LINE_FEED_NEW_LINE      = 1 << 8;
        const ORIGIN                  = 1 << 9;
        const INSERT                  = 1 << 10;
        const FOCUS_IN_OUT            = 1 << 11;
        const ALT_SCREEN              = 1 << 12;
        const MOUSE_DRAG              = 1 << 13;
        const UTF8_MOUSE              = 1 << 14;
        const ALTERNATE_SCROLL        = 1 << 15;
        const VI                      = 1 << 16;
        const URGENCY_HINTS           = 1 << 17;
        const DISAMBIGUATE_ESC_CODES  = 1 << 18;
        const REPORT_EVENT_TYPES      = 1 << 19;
        const REPORT_ALTERNATE_KEYS   = 1 << 20;
        const REPORT_ALL_KEYS_AS_ESC  = 1 << 21;
        const REPORT_ASSOCIATED_TEXT  = 1 << 22;
        const MOUSE_MODE              = Self::MOUSE_REPORT_CLICK.bits() | Self::MOUSE_MOTION.bits() | Self::MOUSE_DRAG.bits();
        const KITTY_KEYBOARD_PROTOCOL = Self::DISAMBIGUATE_ESC_CODES.bits()
                                      | Self::REPORT_EVENT_TYPES.bits()
                                      | Self::REPORT_ALTERNATE_KEYS.bits()
                                      | Self::REPORT_ALL_KEYS_AS_ESC.bits()
                                      | Self::REPORT_ASSOCIATED_TEXT.bits();
         const ANY                    = u32::MAX;
    }
}

impl From<KeyboardModes> for TermMode {
    fn from(value: KeyboardModes) -> Self {
        let mut mode = Self::empty();

        let disambiguate_esc_codes = value.contains(KeyboardModes::DISAMBIGUATE_ESC_CODES);
        mode.set(TermMode::DISAMBIGUATE_ESC_CODES, disambiguate_esc_codes);

        let report_event_types = value.contains(KeyboardModes::REPORT_EVENT_TYPES);
        mode.set(TermMode::REPORT_EVENT_TYPES, report_event_types);

        let report_alternate_keys = value.contains(KeyboardModes::REPORT_ALTERNATE_KEYS);
        mode.set(TermMode::REPORT_ALTERNATE_KEYS, report_alternate_keys);

        let report_all_keys_as_esc = value.contains(KeyboardModes::REPORT_ALL_KEYS_AS_ESC);
        mode.set(TermMode::REPORT_ALL_KEYS_AS_ESC, report_all_keys_as_esc);

        let report_associated_text = value.contains(KeyboardModes::REPORT_ASSOCIATED_TEXT);
        mode.set(TermMode::REPORT_ASSOCIATED_TEXT, report_associated_text);

        mode
    }
}

impl Default for TermMode {
    fn default() -> TermMode {
        TermMode::SHOW_CURSOR
            | TermMode::LINE_WRAP
            | TermMode::ALTERNATE_SCROLL
            | TermMode::URGENCY_HINTS
    }
}

/// Convert a terminal point to a viewport relative point.
#[inline]
pub fn point_to_viewport(display_offset: usize, point: Point) -> Option<Point<usize>> {
    let viewport_line = point.line.0 + display_offset as i32;
    usize::try_from(viewport_line).ok().map(|line| Point::new(line, point.column))
}

/// Convert a viewport relative point to a terminal point.
#[inline]
pub fn viewport_to_point(display_offset: usize, point: Point<usize>) -> Point {
    let line = Line(point.line as i32) - display_offset;
    Point::new(line, point.column)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineDamageBounds {
    /// Damaged line number.
    pub line: usize,

    /// Leftmost damaged column.
    pub left: usize,

    /// Rightmost damaged column.
    pub right: usize,
}

impl LineDamageBounds {
    #[inline]
    pub fn new(line: usize, left: usize, right: usize) -> Self {
        Self { line, left, right }
    }

    #[inline]
    pub fn undamaged(line: usize, num_cols: usize) -> Self {
        Self { line, left: num_cols, right: 0 }
    }

    #[inline]
    pub fn reset(&mut self, num_cols: usize) {
        *self = Self::undamaged(self.line, num_cols);
    }

    #[inline]
    pub fn expand(&mut self, left: usize, right: usize) {
        self.left = cmp::min(self.left, left);
        self.right = cmp::max(self.right, right);
    }

    #[inline]
    pub fn is_damaged(&self) -> bool {
        self.left <= self.right
    }
}

/// Terminal damage information collected since the last [`Term::reset_damage`] call.
#[derive(Debug)]
pub enum TermDamage<'a> {
    /// The entire terminal is damaged.
    Full,

    /// Iterator over damaged lines in the terminal.
    Partial(TermDamageIterator<'a>),
}

/// Iterator over the terminal's viewport damaged lines.
#[derive(Clone, Debug)]
pub struct TermDamageIterator<'a> {
    line_damage: slice::Iter<'a, LineDamageBounds>,
    display_offset: usize,
}

impl<'a> TermDamageIterator<'a> {
    pub fn new(line_damage: &'a [LineDamageBounds], display_offset: usize) -> Self {
        let num_lines = line_damage.len();
        // Filter out invisible damage.
        let line_damage = &line_damage[..num_lines.saturating_sub(display_offset)];
        Self { display_offset, line_damage: line_damage.iter() }
    }
}

impl Iterator for TermDamageIterator<'_> {
    type Item = LineDamageBounds;

    fn next(&mut self) -> Option<Self::Item> {
        self.line_damage.find_map(|line| {
            line.is_damaged().then_some(LineDamageBounds::new(
                line.line + self.display_offset,
                line.left,
                line.right,
            ))
        })
    }
}

/// State of the terminal damage.
struct TermDamageState {
    /// Hint whether terminal should be damaged entirely regardless of the actual damage changes.
    full: bool,

    /// Information about damage on terminal lines.
    lines: Vec<LineDamageBounds>,

    /// Old terminal cursor point.
    last_cursor: Point,
}

impl TermDamageState {
    fn new(num_cols: usize, num_lines: usize) -> Self {
        let lines =
            (0..num_lines).map(|line| LineDamageBounds::undamaged(line, num_cols)).collect();

        Self { full: true, lines, last_cursor: Default::default() }
    }

    #[inline]
    fn resize(&mut self, num_cols: usize, num_lines: usize) {
        // Reset point, so old cursor won't end up outside of the viewport.
        self.last_cursor = Default::default();
        self.full = true;

        self.lines.clear();
        self.lines.reserve(num_lines);
        for line in 0..num_lines {
            self.lines.push(LineDamageBounds::undamaged(line, num_cols));
        }
    }

    /// Damage point inside of the viewport.
    #[inline]
    fn damage_point(&mut self, point: Point<usize>) {
        self.damage_line(point.line, point.column.0, point.column.0);
    }

    /// Expand `line`'s damage to span at least `left` to `right` column.
    #[inline]
    fn damage_line(&mut self, line: usize, left: usize, right: usize) {
        self.lines[line].expand(left, right);
    }

    /// Reset information about terminal damage.
    fn reset(&mut self, num_cols: usize) {
        self.full = false;
        self.lines.iter_mut().for_each(|line| line.reset(num_cols));
    }
}

/// Where a queued escape arrived in the grid, captured at dispatch time.
///
/// **Named for the moment, not for the caller.** It was `ApcAnchor` while APC
/// was its only user; [`UnhandledOsc`] is the second, and a type named for one
/// of two consumers misleads everyone who has not opened this file. The
/// property it denotes was never about APC — it is *where the parser was when
/// this arrived* — so the name is now the concept.
///
/// The kitty graphics protocol anchors a placement at the cursor position when
/// the final chunk is received; OSC 133 marks a prompt at the cursor position
/// when the mark arrives. In both cases that position is **not recoverable
/// later**: anything following the escape in the same `read()` — a shell prompt
/// after `icat`, or a command's entire output after its prompt mark, which are
/// the ordinary cases — is parsed before the embedder gets to look, so by then
/// the cursor has moved on. Hence capture at dispatch, not at drain.
///
/// Measured rather than argued, on the OSC 133 side, at a 5-row grid with seven
/// lines of output following the mark in one `advance`: the mark's true
/// absolute row is `0` and a drain-time read computes `7`. The error is the
/// volume of output that followed, so it is unbounded in use and zero in any
/// test whose command prints nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchAnchor {
    /// Cursor position at the moment the payload was dispatched.
    pub point: Point,

    /// Absolute row, stable across later scrolling.
    ///
    /// `Grid::scrolled_off() + point.line` at dispatch. Bytes following the
    /// escape in the same `read()` can *scroll* the grid, not merely advance the
    /// cursor, so [`Self::point`]'s line is stale by drain time in exactly the
    /// way its column was. This is not: to find the row now, subtract
    /// `Grid::scrolled_off()` as it is *then*.
    ///
    /// It is deliberately an absolute coordinate rather than a counter for the
    /// consumer to subtract. The position can only be answered correctly at
    /// dispatch, so it is answered once, here.
    ///
    /// Signed because the row may have scrolled above the current screen, in
    /// which case it is negative relative to the viewport — that is a row in
    /// scrollback, or gone entirely.
    ///
    /// # Three cases where an anchor does not mean what it looks like
    ///
    /// - **Alternate screen.** The alt grid keeps no history, so lines that
    ///   scroll off are discarded rather than accumulated. The counter still
    ///   advances, so an anchor remains valid *within* that screen — but each
    ///   screen has its own grid and its own counter, so an anchor taken on one
    ///   is meaningless against the other. Track placements per screen.
    /// - **`clear_scrollback`.** Drops history beneath an anchor that may
    ///   outlive it. Rows still on screen are unaffected, because nothing
    ///   scrolled; rows that were in scrollback are gone and their anchors now
    ///   name nothing.
    /// - **RIS.** Resets the grid but **not** the counter, which is never
    ///   reset. Anchors taken beforehand are meaningless afterwards and must be
    ///   discarded by the consumer — RIS clears every image in any case.
    ///   Do **not** try to detect staleness by testing `scrolled_off() == 0`:
    ///   it never returns to zero. The counter's monotonicity is what keeps
    ///   this safe, since a stale anchor resolves far outside the grid rather
    ///   than to a plausible wrong row.
    pub absolute_line: i64,

    /// Scrollback offset of the viewport at that moment.
    ///
    /// Note this is **not** a scroll compensator: `Grid::scroll_up` leaves it
    /// untouched while the viewport is pinned to the active area, which is
    /// where output normally arrives. Use [`Self::absolute_line`] for that. It
    /// is recorded because an image placed while the user is scrolled back
    /// needs to know where the viewport was.
    pub display_offset: usize,
}

/// A thing the graphics layer has to know happened, in stream order.
///
/// **One queue, not several.** APC payloads and screen erasures must share an
/// ordering or the consumer cannot answer the only question it has: was this
/// image placed before the erase, or after it? `<image> ESC[2J <image>` arrives
/// in a single `read()`, so two parallel queues drained together would give
/// "two images, one clear" with no way to tell which image survived. That is
/// the same shape as the anchor defect — information that exists only at one
/// moment, discarded before the consumer runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphicsEvent {
    /// An APC payload, with where the cursor was when it arrived.
    Apc { anchor: DispatchAnchor, payload: Vec<u8> },

    /// `ED` — erase in display.
    ///
    /// The **mode is carried, never collapsed**. The protocol's rule is that
    /// `ED 2` clears graphics while `ED 0` and `ED 1` do not, so a consumer
    /// given only "the screen was erased" cannot implement it, and a test of
    /// that rule could not fail. `ClearMode::All` must stay distinguishable
    /// from `Below`, `Above` and `Saved` at the drain.
    ClearScreen { mode: ansi::ClearMode },

    /// `RIS` — full reset.
    Reset,

    /// The terminal was resized, in cells.
    Resize { columns: usize, screen_lines: usize },
}

/// One OSC that `vte` does not implement, exactly as it arrived.
///
/// **zestful addition to upstream alacritty_terminal.** The zestful `vte` fork
/// hands every OSC it has no arm for to `Handler::osc_unhandled` rather than
/// logging and dropping it, and this is where those land. `Term` does no
/// interpretation whatever — it does not know what OSC 7, 9;4, 133 or 777 mean,
/// exactly as it does not know what the kitty graphics protocol is.
///
/// # Why the raw params and not a parsed thing
///
/// The embedder decides which OSCs it implements, and that set will grow. A
/// type that parsed here would have to be extended in this fork every time the
/// embedder wanted one more, which is the coupling the passthrough exists to
/// remove. `vte`'s own doc for the hook says the same in the other direction:
/// implementing one is "a match arm here rather than a second parser in the
/// embedder's PTY read path".
///
/// # An anchor is not an interpretation
///
/// The section above argues this type must not PARSE, and it still must not.
/// [`Self::anchor`] does not: it records where the parser was, which is a fact
/// about the stream rather than about the sequence's meaning, and `Term` still
/// does not know what OSC 133 is.
///
/// The distinction that matters is who CAN answer. Growing a parsed field
/// couples this fork to the embedder's OSC set — the coupling the passthrough
/// exists to remove — because the embedder could have parsed it itself. The
/// position could not: it exists only at dispatch and is gone by the drain, so
/// declining to record it does not leave the work to the embedder, it destroys
/// the answer. See [`DispatchAnchor`], which makes that case generally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnhandledOsc {
    /// The raw semicolon-split sequence, owned. `params[0]` is the OSC number.
    ///
    /// Owned because the borrow `vte` passes lives only for the dispatch call,
    /// and this queue outlives it by design — see [`Term::take_unhandled_oscs`].
    pub params: Vec<Vec<u8>>,

    /// Where the parser was when this OSC arrived.
    ///
    /// **Carried for every unhandled OSC, not only the ones that want it**, and
    /// the reason is that the alternative is not "carry it later" but "cannot".
    /// A consumer that discovers it needs a position discovers it too late; by
    /// then the queue has been drained and the grid has moved on.
    ///
    /// Most OSCs do not care. OSC 9;4 progress and OSC 777 notifications are
    /// about the pane, not about a place in it, and their handlers ignore this.
    /// OSC 133's four marks are positions by definition — a prompt mark whose
    /// row is unknown cannot be navigated to — and that is what this is for.
    ///
    /// See [`DispatchAnchor`] for the conversion back to a live row, and for
    /// the three cases (alternate screen, `clear_scrollback`, RIS) where an
    /// anchor does not mean what it looks like.
    pub anchor: DispatchAnchor,
}

pub struct Term<T> {
    /// Graphics-relevant events since the last drain, oldest first.
    ///
    /// **zestful addition to upstream alacritty_terminal.** The kitty graphics
    /// protocol arrives over APC, which upstream `vte` discards outright; the
    /// zestful `vte` fork delivers it to `Handler::apc_dispatch`, and this is
    /// where it lands. It is a queue rather than a callback because `Term` is
    /// filled on alacritty's event-loop thread behind a `FairMutex` and read
    /// from another thread — see `take_apc_payloads`.
    graphics_events: Vec<GraphicsEvent>,

    /// Unhandled OSCs and opted-in title changes, in parser order. The
    /// embedder drains the queue outside the parser thread.
    osc_output: VecDeque<OscOutput>,
    queue_osc_titles: bool,
    queued_title_count: usize,
    osc_output_lost_title: bool,
    parser_observer: Option<Box<dyn FnMut(ParserObservation<'_>) + Send>>,
    apc_hook: Option<ApcHook<T>>,

    /// The embedder's colour scheme, light or dark, if it has said.
    ///
    /// **zestful addition.** Answers `CSI ? 996 n`. Set by
    /// [`Term::set_color_scheme`], which also reports a change while
    /// [`Self::color_scheme_reports`] is on.
    color_scheme: Option<ColorScheme>,

    /// Whether the program asked to be told when the colour scheme changes,
    /// with `CSI ? 2031 h` (**zestful addition**). A field rather than a
    /// [`TermMode`] flag, so upstream's mode set is unchanged.
    color_scheme_reports: bool,

    /// Whether the program asked for mouse reports in pixels, with
    /// `CSI ? 1016 h` (**zestful addition**). The embedder encodes the
    /// reports; this only remembers the ask, and answers DECRQM for it. A
    /// field rather than a [`TermMode`] flag, for the reason
    /// [`Self::color_scheme_reports`] is one.
    sgr_pixel_mouse: bool,

    /// Terminal focus controlling the cursor shape.
    pub is_focused: bool,

    /// Cursor for keyboard selection.
    pub vi_mode_cursor: ViModeCursor,

    pub selection: Option<Selection>,

    /// Currently active grid.
    ///
    /// Tracks the screen buffer currently in use. While the alternate screen buffer is active,
    /// this will be the alternate grid. Otherwise it is the primary screen buffer.
    grid: Grid<Cell>,

    /// Currently inactive grid.
    ///
    /// Opposite of the active grid. While the alternate screen buffer is active, this will be the
    /// primary grid. Otherwise it is the alternate screen buffer.
    inactive_grid: Grid<Cell>,

    /// Index into `charsets`, pointing to what ASCII is currently being mapped to.
    active_charset: CharsetIndex,

    /// Tabstops.
    tabs: TabStops,

    /// Mode flags.
    mode: TermMode,

    /// Scroll region.
    ///
    /// Range going from top to bottom of the terminal, indexed from the top of the viewport.
    scroll_region: Range<Line>,

    /// Modified terminal colors.
    colors: Colors,

    /// Current style of the cursor.
    cursor_style: Option<CursorStyle>,

    /// Proxy for sending events to the event loop.
    event_proxy: T,

    /// Current title of the window.
    title: Option<String>,

    /// Stack of saved window titles. When a title is popped from this stack, the `title` for the
    /// term is set.
    title_stack: Vec<Option<String>>,

    /// The stack for the keyboard modes.
    keyboard_mode_stack: Vec<KeyboardModes>,

    /// Currently inactive keyboard mode stack.
    inactive_keyboard_mode_stack: Vec<KeyboardModes>,

    /// Information about damaged cells.
    damage: TermDamageState,

    /// Config directly for the terminal.
    config: Config,
}

/// Output that an embedder can read in the order it was parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscOutput {
    Unhandled(UnhandledOsc),
    TitleChanged(Option<String>),
}

/// Read-only observations made synchronously in parser order.
#[derive(Debug, Clone, Copy)]
pub enum ParserObservation<'a> {
    /// The same dispatch that queues an [`OscOutput::Unhandled`].
    UnhandledOsc(&'a [&'a [u8]]),
    /// A decoded character and the cell it was written to.
    CellWrite { character: char, position: Point, at_right_margin: bool },
    /// An explicit line feed. Soft wrapping does not produce this event.
    LineFeed,
    /// The erase-in-display operation and its original mode.
    ClearScreen(ansi::ClearMode),
    /// RIS is about to reset the terminal.
    Reset,
}

/// See [`Term::set_apc_hook`].
type ApcHook<T> = Box<dyn FnMut(&mut Term<T>) + Send>;

/// Configuration options for the [`Term`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The maximum amount of scrolling history.
    pub scrolling_history: usize,

    /// Default cursor style to reset the cursor to.
    pub default_cursor_style: CursorStyle,

    /// Cursor style for Vi mode.
    pub vi_mode_cursor_style: Option<CursorStyle>,

    /// The characters which terminate semantic selection.
    ///
    /// The default value is [`SEMANTIC_ESCAPE_CHARS`].
    pub semantic_escape_chars: String,

    /// Whether to enable kitty keyboard protocol.
    pub kitty_keyboard: bool,

    /// OSC52 support mode.
    pub osc52: Osc52,

    /// Whether growing the viewport leaves the scrollback alone.
    ///
    /// **zestful addition.** `false` is upstream's behaviour; see
    /// `Grid::grow_keeps_history` for what turning it on is for.
    pub grow_keeps_history: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scrolling_history: 10000,
            semantic_escape_chars: SEMANTIC_ESCAPE_CHARS.to_owned(),
            default_cursor_style: Default::default(),
            vi_mode_cursor_style: Default::default(),
            kitty_keyboard: Default::default(),
            osc52: Default::default(),
            grow_keeps_history: false,
        }
    }
}

/// OSC 52 behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize), serde(rename_all = "lowercase"))]
pub enum Osc52 {
    /// The handling of the escape sequence is disabled.
    Disabled,
    /// Only copy sequence is accepted.
    ///
    /// This option is the default as a compromise between entirely
    /// disabling it (the most secure) and allowing `paste` (the less secure).
    #[default]
    OnlyCopy,
    /// Only paste sequence is accepted.
    OnlyPaste,
    /// Both are accepted.
    CopyPaste,
}

impl<T> Term<T> {
    #[inline]
    pub fn scroll_display(&mut self, scroll: Scroll)
    where
        T: EventListener,
    {
        let old_display_offset = self.grid.display_offset();
        self.grid.scroll_display(scroll);
        self.event_proxy.send_event(Event::MouseCursorDirty);

        // Clamp vi mode cursor to the viewport.
        let viewport_start = -(self.grid.display_offset() as i32);
        let viewport_end = viewport_start + self.bottommost_line().0;
        let vi_cursor_line = &mut self.vi_mode_cursor.point.line.0;
        *vi_cursor_line = cmp::min(viewport_end, cmp::max(viewport_start, *vi_cursor_line));
        self.vi_mode_recompute_selection();

        // Damage everything if display offset changed.
        if old_display_offset != self.grid().display_offset() {
            self.mark_fully_damaged();
        }
    }

    pub fn new<D: Dimensions>(config: Config, dimensions: &D, event_proxy: T) -> Term<T> {
        let num_cols = dimensions.columns();
        let num_lines = dimensions.screen_lines();

        let history_size = config.scrolling_history;
        let mut grid = Grid::new(num_lines, num_cols, history_size);
        let mut inactive_grid = Grid::new(num_lines, num_cols, 0);
        // Both grids: the alternate screen is swapped in by value, so a flag
        // set on only one would change behaviour with the screen.
        grid.grow_keeps_history = config.grow_keeps_history;
        inactive_grid.grow_keeps_history = config.grow_keeps_history;

        let tabs = TabStops::new(grid.columns());

        let scroll_region = Line(0)..Line(grid.screen_lines() as i32);

        // Initialize terminal damage, covering the entire terminal upon launch.
        let damage = TermDamageState::new(num_cols, num_lines);

        Term {
            inactive_grid,
            scroll_region,
            event_proxy,
            damage,
            config,
            grid,
            tabs,
            inactive_keyboard_mode_stack: Default::default(),
            keyboard_mode_stack: Default::default(),
            active_charset: Default::default(),
            vi_mode_cursor: Default::default(),
            cursor_style: Default::default(),
            colors: color::Colors::default(),
            title_stack: Default::default(),
            graphics_events: Vec::new(),
            color_scheme: None,
            color_scheme_reports: false,
            sgr_pixel_mouse: false,
            osc_output: VecDeque::new(),
            queue_osc_titles: false,
            queued_title_count: 0,
            osc_output_lost_title: false,
            parser_observer: None,
            apc_hook: None,
            is_focused: Default::default(),
            selection: Default::default(),
            title: Default::default(),
            mode: Default::default(),
        }
    }

    /// Collect the information about the changes in the lines, which
    /// could be used to minimize the amount of drawing operations.
    ///
    /// The user controlled elements, like `Vi` mode cursor and `Selection` are **not** part of the
    /// collected damage state. Those could easily be tracked by comparing their old and new
    /// value between adjacent frames.
    ///
    /// After reading damage [`reset_damage`] should be called.
    ///
    /// [`reset_damage`]: Self::reset_damage
    #[must_use]
    pub fn damage(&mut self) -> TermDamage<'_> {
        // Ensure the entire terminal is damaged after entering insert mode.
        // Leaving is handled in the ansi handler.
        if self.mode.contains(TermMode::INSERT) {
            self.mark_fully_damaged();
        }

        let previous_cursor = mem::replace(&mut self.damage.last_cursor, self.grid.cursor.point);

        if self.damage.full {
            return TermDamage::Full;
        }

        // Add information about old cursor position and new one if they are not the same, so we
        // cover everything that was produced by `Term::input`.
        if self.damage.last_cursor != previous_cursor {
            // Cursor coordinates are always inside viewport even if you have `display_offset`.
            let point = Point::new(previous_cursor.line.0 as usize, previous_cursor.column);
            self.damage.damage_point(point);
        }

        // Always damage current cursor.
        self.damage_cursor();

        // NOTE: damage which changes all the content when the display offset is non-zero (e.g.
        // scrolling) is handled via full damage.
        let display_offset = self.grid().display_offset();
        TermDamage::Partial(TermDamageIterator::new(&self.damage.lines, display_offset))
    }

    /// Resets the terminal damage information.
    pub fn reset_damage(&mut self) {
        self.damage.reset(self.columns());
    }

    #[inline]
    fn mark_fully_damaged(&mut self) {
        self.damage.full = true;
    }

    /// Set new options for the [`Term`].
    pub fn set_options(&mut self, options: Config)
    where
        T: EventListener,
    {
        let old_config = mem::replace(&mut self.config, options);

        let title_event = match &self.title {
            Some(title) => Event::Title(title.clone()),
            None => Event::ResetTitle,
        };

        self.event_proxy.send_event(title_event);

        if self.mode.contains(TermMode::ALT_SCREEN) {
            self.inactive_grid.update_history(self.config.scrolling_history);
        } else {
            self.grid.update_history(self.config.scrolling_history);
        }

        if self.config.kitty_keyboard != old_config.kitty_keyboard {
            self.keyboard_mode_stack = Vec::new();
            self.inactive_keyboard_mode_stack = Vec::new();
            self.mode.remove(TermMode::KITTY_KEYBOARD_PROTOCOL);
        }

        // Damage everything on config updates.
        self.mark_fully_damaged();
    }

    /// Convert the active selection to a String.
    pub fn selection_to_string(&self) -> Option<String> {
        let selection_range = self.selection.as_ref().and_then(|s| s.to_range(self))?;
        let SelectionRange { start, end, .. } = selection_range;

        let mut res = String::new();

        match self.selection.as_ref() {
            Some(Selection { ty: SelectionType::Block, .. }) => {
                for line in (start.line.0..end.line.0).map(Line::from) {
                    res += self
                        .line_to_string(line, start.column..end.column, start.column.0 != 0)
                        .trim_end();
                    res += "\n";
                }

                res += self.line_to_string(end.line, start.column..end.column, true).trim_end();
            },
            Some(Selection { ty: SelectionType::Lines, .. }) => {
                res = self.bounds_to_string(start, end) + "\n";
            },
            _ => {
                res = self.bounds_to_string(start, end);
            },
        }

        Some(res)
    }

    /// Convert range between two points to a String.
    pub fn bounds_to_string(&self, start: Point, end: Point) -> String {
        let mut res = String::new();

        for line in (start.line.0..=end.line.0).map(Line::from) {
            let start_col = if line == start.line { start.column } else { Column(0) };
            let end_col = if line == end.line { end.column } else { self.last_column() };

            res += &self.line_to_string(line, start_col..end_col, line == end.line);
        }

        res.strip_suffix('\n').map(str::to_owned).unwrap_or(res)
    }

    /// Convert a single line in the grid to a String.
    fn line_to_string(
        &self,
        line: Line,
        mut cols: Range<Column>,
        include_wrapped_wide: bool,
    ) -> String {
        let mut text = String::new();

        let grid_line = &self.grid[line];
        let line_length = cmp::min(grid_line.line_length(), cols.end + 1);

        // Include wide char when trailing spacer is selected.
        if grid_line[cols.start].flags.contains(Flags::WIDE_CHAR_SPACER) {
            cols.start -= 1;
        }

        let mut tab_mode = false;
        for column in (cols.start.0..line_length.0).map(Column::from) {
            let cell = &grid_line[column];

            // Skip over cells until next tab-stop once a tab was found.
            if tab_mode {
                if self.tabs[column] || cell.c != ' ' {
                    tab_mode = false;
                } else {
                    continue;
                }
            }

            if cell.c == '\t' {
                tab_mode = true;
            }

            if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                // Push cells primary character.
                text.push(cell.c);

                // Push zero-width characters.
                for c in cell.zerowidth().into_iter().flatten() {
                    text.push(*c);
                }
            }
        }

        if cols.end >= self.columns() - 1
            && (line_length.0 == 0
                || !self.grid[line][line_length - 1].flags.contains(Flags::WRAPLINE))
        {
            text.push('\n');
        }

        // If wide char is not part of the selection, but leading spacer is, include it.
        if line_length == self.columns()
            && line_length.0 >= 2
            && grid_line[line_length - 1].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            && include_wrapped_wide
        {
            text.push(self.grid[line - 1i32][Column(0)].c);
        }

        text
    }

    /// Terminal content required for rendering.
    #[inline]
    pub fn renderable_content(&self) -> RenderableContent<'_>
    where
        T: EventListener,
    {
        RenderableContent::new(self)
    }

    /// Access to the raw grid data structure.
    pub fn grid(&self) -> &Grid<Cell> {
        &self.grid
    }

    /// Mutable access to the raw grid data structure.
    pub fn grid_mut(&mut self) -> &mut Grid<Cell> {
        &mut self.grid
    }

    /// Resize terminal to new dimensions.
    pub fn resize<S: Dimensions>(&mut self, size: S) {
        let old_cols = self.columns();
        let old_lines = self.screen_lines();

        let num_cols = size.columns();
        let num_lines = size.screen_lines();

        if old_cols == num_cols && old_lines == num_lines {
            debug!("Term::resize dimensions unchanged");
            return;
        }

        // zestful: placements are anchored to cells, so a resize re-derives
        // every image's pixel rect. Emitted after the early return, so a
        // no-op resize does not generate an event.
        self.graphics_events
            .push(GraphicsEvent::Resize { columns: num_cols, screen_lines: num_lines });

        debug!("New num_cols is {num_cols} and num_lines is {num_lines}");

        // Move vi mode cursor with the content.
        let history_size = self.history_size();
        let mut delta = num_lines as i32 - old_lines as i32;
        let min_delta = cmp::min(0, num_lines as i32 - self.grid.cursor.point.line.0 - 1);
        delta = cmp::min(cmp::max(delta, min_delta), history_size as i32);
        self.vi_mode_cursor.point.line += delta;

        let is_alt = self.mode.contains(TermMode::ALT_SCREEN);
        self.grid.resize(!is_alt, num_lines, num_cols);
        self.inactive_grid.resize(is_alt, num_lines, num_cols);

        // Invalidate selection and tabs only when necessary.
        if old_cols != num_cols {
            self.selection = None;

            // Recreate tabs list.
            self.tabs.resize(num_cols);
        } else if let Some(selection) = self.selection.take() {
            let max_lines = cmp::max(num_lines, old_lines) as i32;
            let range = Line(0)..Line(max_lines);
            self.selection = selection.rotate(self, &range, -delta);
        }

        // Clamp vi cursor to viewport.
        let vi_point = self.vi_mode_cursor.point;
        let viewport_top = Line(-(self.grid.display_offset() as i32));
        let viewport_bottom = viewport_top + self.bottommost_line();
        self.vi_mode_cursor.point.line =
            cmp::max(cmp::min(vi_point.line, viewport_bottom), viewport_top);
        self.vi_mode_cursor.point.column = cmp::min(vi_point.column, self.last_column());

        // Reset scrolling region.
        self.scroll_region = Line(0)..Line(self.screen_lines() as i32);

        // Resize damage information.
        self.damage.resize(num_cols, num_lines);
    }

    /// Active terminal modes.
    #[inline]
    pub fn mode(&self) -> &TermMode {
        &self.mode
    }

    /// Swap primary and alternate screen buffer.
    pub fn swap_alt(&mut self) {
        if !self.mode.contains(TermMode::ALT_SCREEN) {
            // Set alt screen cursor to the current primary screen cursor.
            self.inactive_grid.cursor = self.grid.cursor.clone();

            // Drop information about the primary screens saved cursor.
            self.grid.saved_cursor = self.grid.cursor.clone();

            // Reset alternate screen contents.
            self.inactive_grid.reset_region(..);
        }

        mem::swap(&mut self.keyboard_mode_stack, &mut self.inactive_keyboard_mode_stack);
        let keyboard_mode =
            self.keyboard_mode_stack.last().copied().unwrap_or(KeyboardModes::NO_MODE).into();
        self.set_keyboard_mode(keyboard_mode, KeyboardModesApplyBehavior::Replace);

        mem::swap(&mut self.grid, &mut self.inactive_grid);
        self.mode ^= TermMode::ALT_SCREEN;
        self.selection = None;
        self.mark_fully_damaged();
        self.run_apc_hook();
    }

    /// **zestful addition.** See [`Term::set_apc_hook`].
    fn run_apc_hook(&mut self) {
        // Taken for the call, so the hook can borrow the whole terminal.
        if let Some(mut hook) = self.apc_hook.take() {
            hook(self);
            self.apc_hook = Some(hook);
        }
    }

    /// Scroll screen down.
    ///
    /// Text moves down; clear at bottom
    /// Expects origin to be in scroll range.
    #[inline]
    fn scroll_down_relative(&mut self, origin: Line, mut lines: usize) {
        trace!("Scrolling down relative: origin={origin}, lines={lines}");

        lines = cmp::min(lines, (self.scroll_region.end - self.scroll_region.start).0 as usize);
        lines = cmp::min(lines, (self.scroll_region.end - origin).0 as usize);

        let region = origin..self.scroll_region.end;

        // Scroll selection.
        self.selection =
            self.selection.take().and_then(|s| s.rotate(self, &region, -(lines as i32)));

        // Scroll vi mode cursor.
        let line = &mut self.vi_mode_cursor.point.line;
        if region.start <= *line && region.end > *line {
            *line = cmp::min(*line + lines, region.end - 1);
        }

        // Scroll between origin and bottom
        self.grid.scroll_down(&region, lines);
        self.mark_fully_damaged();
    }

    /// Scroll screen up
    ///
    /// Text moves up; clear at top
    /// Expects origin to be in scroll range.
    #[inline]
    fn scroll_up_relative(&mut self, origin: Line, mut lines: usize) {
        trace!("Scrolling up relative: origin={origin}, lines={lines}");

        lines = cmp::min(lines, (self.scroll_region.end - self.scroll_region.start).0 as usize);

        let region = origin..self.scroll_region.end;

        // Scroll selection.
        self.selection = self.selection.take().and_then(|s| s.rotate(self, &region, lines as i32));

        self.grid.scroll_up(&region, lines);

        // Scroll vi mode cursor.
        let viewport_top = Line(-(self.grid.display_offset() as i32));
        let top = if region.start == 0 { viewport_top } else { region.start };
        let line = &mut self.vi_mode_cursor.point.line;
        if (top <= *line) && region.end > *line {
            *line = cmp::max(*line - lines, top);
        }
        self.mark_fully_damaged();
    }

    fn deccolm(&mut self)
    where
        T: EventListener,
    {
        // Setting 132 column font makes no sense, but run the other side effects.
        // Clear scrolling region.
        self.set_scrolling_region(1, None);

        // Clear grid.
        self.grid.reset_region(..);
        self.mark_fully_damaged();
    }

    #[inline]
    pub fn exit(&mut self)
    where
        T: EventListener,
    {
        self.event_proxy.send_event(Event::Exit);
    }

    /// Toggle the vi mode.
    #[inline]
    pub fn toggle_vi_mode(&mut self)
    where
        T: EventListener,
    {
        self.mode ^= TermMode::VI;

        if self.mode.contains(TermMode::VI) {
            let display_offset = self.grid.display_offset() as i32;
            if self.grid.cursor.point.line > self.bottommost_line() - display_offset {
                // Move cursor to top-left if terminal cursor is not visible.
                let point = Point::new(Line(-display_offset), Column(0));
                self.vi_mode_cursor = ViModeCursor::new(point);
            } else {
                // Reset vi mode cursor position to match primary cursor.
                self.vi_mode_cursor = ViModeCursor::new(self.grid.cursor.point);
            }
        }

        // Update UI about cursor blinking state changes.
        self.event_proxy.send_event(Event::CursorBlinkingChange);
    }

    /// Move vi mode cursor.
    #[inline]
    pub fn vi_motion(&mut self, motion: ViMotion)
    where
        T: EventListener,
    {
        // Require vi mode to be active.
        if !self.mode.contains(TermMode::VI) {
            return;
        }

        // Move cursor.
        self.vi_mode_cursor = self.vi_mode_cursor.motion(self, motion);
        self.vi_mode_recompute_selection();
    }

    /// Move vi cursor to a point in the grid.
    #[inline]
    pub fn vi_goto_point(&mut self, point: Point)
    where
        T: EventListener,
    {
        // Move viewport to make point visible.
        self.scroll_to_point(point);

        // Move vi cursor to the point.
        self.vi_mode_cursor.point = point;

        self.vi_mode_recompute_selection();
    }

    /// Update the active selection to match the vi mode cursor position.
    #[inline]
    fn vi_mode_recompute_selection(&mut self) {
        // Require vi mode to be active.
        if !self.mode.contains(TermMode::VI) {
            return;
        }

        // Update only if non-empty selection is present.
        if let Some(selection) = self.selection.as_mut().filter(|s| !s.is_empty()) {
            selection.update(self.vi_mode_cursor.point, Side::Left);
            selection.include_all();
        }
    }

    /// Scroll display to point if it is outside of viewport.
    pub fn scroll_to_point(&mut self, point: Point)
    where
        T: EventListener,
    {
        let display_offset = self.grid.display_offset() as i32;
        let screen_lines = self.grid.screen_lines() as i32;

        if point.line < -display_offset {
            let lines = point.line + display_offset;
            self.scroll_display(Scroll::Delta(-lines.0));
        } else if point.line >= (screen_lines - display_offset) {
            let lines = point.line + display_offset - screen_lines + 1i32;
            self.scroll_display(Scroll::Delta(-lines.0));
        }
    }

    /// Jump to the end of a wide cell.
    pub fn expand_wide(&self, mut point: Point, direction: Direction) -> Point {
        let flags = self.grid[point.line][point.column].flags;

        match direction {
            Direction::Right if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) => {
                point.column = Column(1);
                point.line += 1;
            },
            Direction::Right if flags.contains(Flags::WIDE_CHAR) => {
                point.column = cmp::min(point.column + 1, self.last_column());
            },
            Direction::Left if flags.intersects(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER) => {
                if flags.contains(Flags::WIDE_CHAR_SPACER) {
                    point.column -= 1;
                }

                let prev = point.sub(self, Boundary::Grid, 1);
                if self.grid[prev].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    point = prev;
                }
            },
            _ => (),
        }

        point
    }

    #[inline]
    pub fn semantic_escape_chars(&self) -> &str {
        &self.config.semantic_escape_chars
    }

    #[cfg(test)]
    pub(crate) fn set_semantic_escape_chars(&mut self, semantic_escape_chars: &str) {
        self.config.semantic_escape_chars = semantic_escape_chars.into();
    }

    /// Active terminal cursor style.
    ///
    /// While vi mode is active, this will automatically return the vi mode cursor style.
    #[inline]
    pub fn cursor_style(&self) -> CursorStyle {
        let cursor_style = self.cursor_style.unwrap_or(self.config.default_cursor_style);

        if self.mode.contains(TermMode::VI) {
            self.config.vi_mode_cursor_style.unwrap_or(cursor_style)
        } else {
            cursor_style
        }
    }

    pub fn colors(&self) -> &Colors {
        &self.colors
    }

    /// Observe decoded parser operations without replacing their handlers.
    /// The callback runs on the thread that advances the parser.
    pub fn set_parser_observer(
        &mut self,
        observer: impl FnMut(ParserObservation<'_>) + Send + 'static,
    ) {
        self.parser_observer = Some(Box::new(observer));
    }

    /// **zestful addition.** Call `hook` before the parser reads the next byte:
    /// when an APC payload is queued, and after a screen switch, a reset (RIS)
    /// or an erase of the whole screen (`ED 2`).
    ///
    /// A kitty graphics command can move the cursor, and the text after it
    /// must start from there. The others change which pictures such a command
    /// acts on. The embedder drains the queue in the hook. The hook runs on
    /// the thread that advances the parser, and never inside itself.
    pub fn set_apc_hook(&mut self, hook: impl FnMut(&mut Term<T>) + Send + 'static) {
        self.apc_hook = Some(Box::new(hook));
    }

    /// Insert a linebreak at the current cursor position.
    #[inline]
    fn wrapline(&mut self)
    where
        T: EventListener,
    {
        if !self.mode.contains(TermMode::LINE_WRAP) {
            return;
        }

        trace!("Wrapping input");

        self.grid.cursor_cell().flags.insert(Flags::WRAPLINE);

        if self.grid.cursor.point.line + 1 >= self.scroll_region.end {
            self.advance_line();
        } else {
            self.damage_cursor();
            self.grid.cursor.point.line += 1;
        }

        self.grid.cursor.point.column = Column(0);
        self.grid.cursor.input_needs_wrap = false;
        self.damage_cursor();
    }

    /// Write `c` to the cell at the cursor position.
    #[inline(always)]
    fn write_at_cursor(&mut self, c: char) {
        let c = self.grid.cursor.charsets[self.active_charset].map(c);
        let fg = self.grid.cursor.template.fg;
        let bg = self.grid.cursor.template.bg;
        let flags = self.grid.cursor.template.flags;
        let extra = self.grid.cursor.template.extra.clone();

        let mut cursor_cell = self.grid.cursor_cell();

        // Clear all related cells when overwriting a fullwidth cell.
        if cursor_cell.flags.intersects(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER) {
            // Remove wide char and spacer.
            let wide = cursor_cell.flags.contains(Flags::WIDE_CHAR);
            let point = self.grid.cursor.point;
            if wide && point.column < self.last_column() {
                self.grid[point.line][point.column + 1].flags.remove(Flags::WIDE_CHAR_SPACER);
            } else if point.column > 0 {
                self.grid[point.line][point.column - 1].clear_wide();
            }

            // Remove leading spacers.
            if point.column <= 1 && point.line != self.topmost_line() {
                let column = self.last_column();
                self.grid[point.line - 1i32][column].flags.remove(Flags::LEADING_WIDE_CHAR_SPACER);
            }

            cursor_cell = self.grid.cursor_cell();
        }

        cursor_cell.c = c;
        cursor_cell.fg = fg;
        cursor_cell.bg = bg;
        cursor_cell.flags = flags;
        cursor_cell.extra = extra;

        if let Some(observer) = &mut self.parser_observer {
            let position = self.grid.cursor.point;
            let at_right_margin = position.column.0 + 1 == self.grid.columns();
            observer(ParserObservation::CellWrite { character: c, position, at_right_margin });
        }
    }

    #[inline]
    fn advance_line(&mut self) {
        trace!("Linefeed");
        let next = self.grid.cursor.point.line + 1;
        if next == self.scroll_region.end {
            self.scroll_up_relative(self.scroll_region.start, 1);
        } else if next < self.screen_lines() {
            self.damage_cursor();
            self.grid.cursor.point.line += 1;
            self.damage_cursor();
        }
    }

    #[inline]
    fn damage_cursor(&mut self) {
        // The normal cursor coordinates are always in viewport.
        let point =
            Point::new(self.grid.cursor.point.line.0 as usize, self.grid.cursor.point.column);
        self.damage.damage_point(point);
    }

    #[inline]
    fn set_keyboard_mode(&mut self, mode: TermMode, apply: KeyboardModesApplyBehavior) {
        let active_mode = self.mode & TermMode::KITTY_KEYBOARD_PROTOCOL;
        self.mode &= !TermMode::KITTY_KEYBOARD_PROTOCOL;
        let new_mode = match apply {
            KeyboardModesApplyBehavior::Replace => mode,
            KeyboardModesApplyBehavior::Union => active_mode.union(mode),
            KeyboardModesApplyBehavior::Difference => active_mode.difference(mode),
        };
        trace!("Setting keyboard mode to {new_mode:?}");
        self.mode |= new_mode;
    }
}

impl<T> Dimensions for Term<T> {
    #[inline]
    fn columns(&self) -> usize {
        self.grid.columns()
    }

    #[inline]
    fn screen_lines(&self) -> usize {
        self.grid.screen_lines()
    }

    #[inline]
    fn total_lines(&self) -> usize {
        self.grid.total_lines()
    }
}

impl<T> Term<T> {
    /// Take every graphics event since the last call, in stream order.
    ///
    /// APC payloads carry the [`DispatchAnchor`] captured when they arrived.
    ///
    /// **zestful addition to upstream alacritty_terminal.** Draining rather
    /// than borrowing keeps the `FairMutex` held for the move alone: the caller
    /// takes the lock, swaps the queue out, and releases it before decoding.
    #[inline]
    pub fn take_graphics_events(&mut self) -> Vec<GraphicsEvent> {
        core::mem::take(&mut self.graphics_events)
    }

    /// Whether any graphics event is waiting, without taking the queue.
    #[inline]
    pub fn has_graphics_events(&self) -> bool {
        !self.graphics_events.is_empty()
    }

    /// Whether the program asked for SGR mouse reports in pixels, with
    /// `CSI ? 1016 h` (**zestful addition**).
    ///
    /// Like the other mouse modes, this is the embedder's to act on: the
    /// terminal never writes a mouse report itself.
    #[inline]
    pub fn sgr_pixel_mouse(&self) -> bool {
        self.sgr_pixel_mouse
    }

    /// Tell the terminal whether the embedder's colour scheme is light or
    /// dark (**zestful addition**).
    ///
    /// Answers `CSI ? 996 n` from then on. A change, while the program has
    /// `CSI ? 2031 h` on, is reported to it unasked, which is how a TUI learns
    /// to re-query its palette after a light/dark switch. Setting the scheme
    /// it already has reports nothing.
    pub fn set_color_scheme(&mut self, scheme: ColorScheme)
    where
        T: EventListener,
    {
        if self.color_scheme == Some(scheme) {
            return;
        }
        self.color_scheme = Some(scheme);
        if self.color_scheme_reports {
            self.report_color_scheme();
        }
    }

    fn report_color_scheme(&mut self)
    where
        T: EventListener,
    {
        let Some(scheme) = self.color_scheme else {
            return;
        };
        let code = match scheme {
            ColorScheme::Dark => 1,
            ColorScheme::Light => 2,
        };
        self.event_proxy.send_event(Event::PtyWrite(format!("\x1b[?997;{code}n")));
    }

    /// Take every unhandled OSC since the last drain, in stream order.
    ///
    /// **zestful addition to upstream alacritty_terminal.** Draining rather
    /// than borrowing keeps the `FairMutex` held for the move alone, exactly as
    /// [`Self::take_graphics_events`] does: the caller takes the lock, swaps
    /// the queue out, and releases it before deciding what any of it means.
    #[inline]
    pub fn take_unhandled_oscs(&mut self) -> Vec<UnhandledOsc> {
        self.take_osc_output()
            .into_iter()
            .filter_map(|event| match event {
                OscOutput::Unhandled(osc) => Some(osc),
                OscOutput::TitleChanged(_) => None,
            })
            .collect()
    }

    /// Queue title changes alongside unhandled OSCs at their dispatch position.
    pub fn queue_osc_titles(&mut self) {
        self.queue_osc_titles = true;
    }

    /// Take the queued output in parser order.
    ///
    /// Title capture keeps the most recent 128 title changes. The listener
    /// still delivers titles, and the queue retains every unhandled OSC.
    /// Read [`Self::osc_output_lost_title`] before draining to detect missing
    /// title changes.
    pub fn take_osc_output(&mut self) -> Vec<OscOutput> {
        self.queued_title_count = 0;
        self.osc_output_lost_title = false;
        mem::take(&mut self.osc_output).into()
    }

    /// Whether overflow discarded a title change from the pending OSC output.
    pub fn osc_output_lost_title(&self) -> bool {
        self.osc_output_lost_title
    }

    /// The current title, including any change dropped from the OSC queue.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    fn push_osc_output(&mut self, output: OscOutput) {
        if matches!(output, OscOutput::TitleChanged(_)) {
            if self.queued_title_count == MAX_QUEUED_OSC_TITLES {
                let oldest = self
                    .osc_output
                    .iter()
                    .position(|event| matches!(event, OscOutput::TitleChanged(_)))
                    .expect("a full title queue has a title");
                self.osc_output.remove(oldest);
                self.osc_output_lost_title = true;
            } else {
                self.queued_title_count += 1;
            }
        }
        self.osc_output.push_back(output);
    }

    /// Whether any unhandled OSC is waiting, without taking the queue.
    #[inline]
    pub fn has_unhandled_oscs(&self) -> bool {
        self.osc_output.iter().any(|event| matches!(event, OscOutput::Unhandled(_)))
    }
}

/// The SGR parameters that reproduce `template`'s attributes, for a DECRQSS
/// reply: always `0` first, then one entry per attribute in xterm's order,
/// joined by `;`. Styled underlines and colours use colon sub-parameters
/// (`4:3`, `38:2::r:g:b`), the form a program that sent them expects back.
fn sgr_report(template: &Cell) -> String {
    let mut sgr = vec![String::from("0")];
    let flags = template.flags;
    for (flag, code) in [
        (Flags::BOLD, "1"),
        (Flags::DIM, "2"),
        (Flags::ITALIC, "3"),
        (Flags::UNDERLINE, "4"),
        (Flags::DOUBLE_UNDERLINE, "4:2"),
        (Flags::UNDERCURL, "4:3"),
        (Flags::DOTTED_UNDERLINE, "4:4"),
        (Flags::DASHED_UNDERLINE, "4:5"),
        (Flags::INVERSE, "7"),
        (Flags::HIDDEN, "8"),
        (Flags::STRIKEOUT, "9"),
    ] {
        if flags.contains(flag) {
            sgr.push(code.into());
        }
    }
    sgr.extend(color_report(template.fg, 30, 90, 38));
    sgr.extend(color_report(template.bg, 40, 100, 48));
    if let Some(color) = template.underline_color() {
        sgr.extend(color_report(color, 58, 58, 58));
    }
    sgr.join(";")
}

/// One colour as an SGR parameter. `None` for the default colour, which `0`
/// already restores. `base` and `bright` are the first codes of the 8 normal
/// and 8 bright colours, and `extended` the 256-colour and RGB lead-in; the
/// underline colour has no short codes, so it passes `58` for all three and
/// takes the extended form.
fn color_report(color: Color, base: usize, bright: usize, extended: usize) -> Option<String> {
    let index = match color {
        Color::Spec(Rgb { r, g, b }) => return Some(format!("{extended}:2::{r}:{g}:{b}")),
        Color::Indexed(index) => index as usize,
        Color::Named(named) => named as usize,
    };
    match index {
        0..=7 if base != extended => Some((base + index).to_string()),
        8..=15 if bright != extended => Some((bright + index - 8).to_string()),
        0..=255 => Some(format!("{extended}:5:{index}")),
        // Foreground, Background and the dim variants: the default colour.
        _ => None,
    }
}

impl<T: EventListener> Handler for Term<T> {
    /// **zestful addition.** DECRQSS: report a setting's value.
    ///
    /// Only SGR (`m`) is reported, from the attributes the next printed cell
    /// would get, as `DCS 1 $ r 0;<attrs> m ST`. Every other setting is
    /// answered `DCS 0 $ r ST`, "not a valid request", which is xterm's answer
    /// to one it does not know, so a program that asks gets a reply instead of
    /// waiting out a timeout.
    ///
    /// The SGR report is what Neovim reads to decide whether to send styled
    /// underlines: it sets `CSI 4:3 m`, asks, and enables undercurl and
    /// underline colour only for a reply of `1$r4:3m` or `1$r0;4:3m` (ZT-1855).
    fn request_status_string(&mut self, setting: &[u8]) {
        let reply = match setting {
            b"m" => format!("\x1bP1$r{}m\x1b\\", sgr_report(&self.grid.cursor.template)),
            _ => {
                debug!("Unsupported DECRQSS setting {:?}", String::from_utf8_lossy(setting));
                String::from("\x1bP0$r\x1b\\")
            },
        };
        self.event_proxy.send_event(Event::PtyWrite(reply));
    }

    /// **zestful addition.** Queue an APC payload, with the cursor position it
    /// arrived at, for the embedder to drain.
    ///
    /// Deliberately does no interpretation: `Term` does not know what the kitty
    /// graphics protocol is. But it *must* capture the anchor here rather than
    /// leave it to the embedder, because this is the only moment the position
    /// still exists — see [`DispatchAnchor`].
    #[inline]
    fn apc_dispatch(&mut self, bytes: &[u8]) {
        let anchor = DispatchAnchor {
            point: self.grid.cursor.point,
            absolute_line: self.grid.scrolled_off() as i64
                + i64::from(self.grid.cursor.point.line.0),
            display_offset: self.grid.display_offset(),
        };
        self.graphics_events.push(GraphicsEvent::Apc { anchor, payload: bytes.to_vec() });

        self.run_apc_hook();
    }

    /// **zestful addition.** Queue an OSC `vte` does not implement, for the
    /// embedder to drain.
    ///
    /// Deliberately does no interpretation, for [`Self::apc_dispatch`]'s reason
    /// stated the other way round: `Term` does not know what OSC 7, 9;4, 133 or
    /// 777 mean, and the set of OSCs the embedder implements is the embedder's
    /// to grow. It also captures no anchor — a progress report and a toast are
    /// about the session rather than about a cell, so unlike an APC payload
    /// there is no position here that stops existing after this call.
    ///
    /// Any unhandled OSC can enter the queue. The embedder chooses which
    /// sequences to interpret.
    #[inline]
    fn osc_unhandled(&mut self, params: &[&[u8]]) {
        // The anchor is captured HERE and cannot be captured anywhere else --
        // `Term::take_unhandled_oscs` runs after a whole `read()` is parsed, so
        // the cursor has moved and, if the output scrolled, the row this OSC
        // marked is no longer the row the cursor is on. Same defect, same
        // remedy and same shape as `apc_dispatch` below.
        let anchor = DispatchAnchor {
            point: self.grid.cursor.point,
            absolute_line: self.grid.scrolled_off() as i64
                + i64::from(self.grid.cursor.point.line.0),
            display_offset: self.grid.display_offset(),
        };
        self.push_osc_output(OscOutput::Unhandled(UnhandledOsc {
            params: params.iter().map(|p| p.to_vec()).collect(),
            anchor,
        }));
        if let Some(observer) = &mut self.parser_observer {
            observer(ParserObservation::UnhandledOsc(params));
        }
    }

    /// A character to be displayed.
    #[inline(never)]
    fn input(&mut self, c: char) {
        // Number of cells the char will occupy.
        let width = match c.width() {
            Some(width) => width,
            None => return,
        };

        // Handle zero-width characters.
        if width == 0 {
            // Get previous column.
            let mut column = self.grid.cursor.point.column;
            if !self.grid.cursor.input_needs_wrap {
                column.0 = column.saturating_sub(1);
            }

            // Put zerowidth characters over first fullwidth character cell.
            let line = self.grid.cursor.point.line;
            if self.grid[line][column].flags.contains(Flags::WIDE_CHAR_SPACER) {
                column.0 = column.saturating_sub(1);
            }

            self.grid[line][column].push_zerowidth(c);
            if let Some(observer) = &mut self.parser_observer {
                let position = Point::new(line, column);
                let at_right_margin = column.0 + 1 == self.grid.columns();
                observer(ParserObservation::CellWrite { character: c, position, at_right_margin });
            }
            return;
        }

        // Move cursor to next line.
        if self.grid.cursor.input_needs_wrap {
            self.wrapline();
        }

        // If in insert mode, first shift cells to the right.
        let columns = self.columns();
        if self.mode.contains(TermMode::INSERT) && self.grid.cursor.point.column + width < columns {
            let line = self.grid.cursor.point.line;
            let col = self.grid.cursor.point.column;
            let row = &mut self.grid[line][..];

            for col in (col.0..(columns - width)).rev() {
                row.swap(col + width, col);
            }
        }

        if width == 1 {
            self.write_at_cursor(c);
        } else {
            if self.grid.cursor.point.column + 1 >= columns {
                if self.mode.contains(TermMode::LINE_WRAP) {
                    // Insert placeholder before wide char if glyph does not fit in this row.
                    self.grid.cursor.template.flags.insert(Flags::LEADING_WIDE_CHAR_SPACER);
                    self.write_at_cursor(' ');
                    self.grid.cursor.template.flags.remove(Flags::LEADING_WIDE_CHAR_SPACER);
                    self.wrapline();
                } else {
                    // Prevent out of bounds crash when linewrapping is disabled.
                    self.grid.cursor.input_needs_wrap = true;
                    return;
                }
            }

            // Write full width glyph to current cursor cell.
            self.grid.cursor.template.flags.insert(Flags::WIDE_CHAR);
            self.write_at_cursor(c);
            self.grid.cursor.template.flags.remove(Flags::WIDE_CHAR);

            // Write spacer to cell following the wide glyph.
            self.grid.cursor.point.column += 1;
            self.grid.cursor.template.flags.insert(Flags::WIDE_CHAR_SPACER);
            self.write_at_cursor(' ');
            self.grid.cursor.template.flags.remove(Flags::WIDE_CHAR_SPACER);
        }

        if self.grid.cursor.point.column + 1 < columns {
            self.grid.cursor.point.column += 1;
        } else {
            self.grid.cursor.input_needs_wrap = true;
        }
    }

    #[inline]
    fn decaln(&mut self) {
        trace!("Decalnning");

        for line in (0..self.screen_lines()).map(Line::from) {
            for column in 0..self.columns() {
                let cell = &mut self.grid[line][Column(column)];
                *cell = Cell::default();
                cell.c = 'E';
            }
        }

        self.mark_fully_damaged();
    }

    #[inline]
    fn goto(&mut self, line: i32, col: usize) {
        let line = Line(line);
        let col = Column(col);

        trace!("Going to: line={line}, col={col}");
        let (y_offset, max_y) = if self.mode.contains(TermMode::ORIGIN) {
            (self.scroll_region.start, self.scroll_region.end - 1)
        } else {
            (Line(0), self.bottommost_line())
        };

        self.damage_cursor();
        self.grid.cursor.point.line = cmp::max(cmp::min(line + y_offset, max_y), Line(0));
        self.grid.cursor.point.column = cmp::min(col, self.last_column());
        self.damage_cursor();
        self.grid.cursor.input_needs_wrap = false;
    }

    #[inline]
    fn goto_line(&mut self, line: i32) {
        trace!("Going to line: {line}");
        self.goto(line, self.grid.cursor.point.column.0)
    }

    #[inline]
    fn goto_col(&mut self, col: usize) {
        trace!("Going to column: {col}");
        self.goto(self.grid.cursor.point.line.0, col)
    }

    #[inline]
    fn insert_blank(&mut self, count: usize) {
        let cursor = &self.grid.cursor;
        let bg = cursor.template.bg;

        // Ensure inserting within terminal bounds
        let count = cmp::min(count, self.columns() - cursor.point.column.0);

        let source = cursor.point.column;
        let destination = cursor.point.column.0 + count;
        let num_cells = self.columns() - destination;

        let line = cursor.point.line;
        self.damage.damage_line(line.0 as usize, 0, self.columns() - 1);

        let row = &mut self.grid[line][..];

        for offset in (0..num_cells).rev() {
            row.swap(destination + offset, source.0 + offset);
        }

        // Cells were just moved out toward the end of the line;
        // fill in between source and dest with blanks.
        for cell in &mut row[source.0..destination] {
            *cell = bg.into();
        }
    }

    #[inline]
    fn move_up(&mut self, lines: usize) {
        trace!("Moving up: {lines}");

        let line = self.grid.cursor.point.line - lines;
        let column = self.grid.cursor.point.column;
        self.goto(line.0, column.0)
    }

    #[inline]
    fn move_down(&mut self, lines: usize) {
        trace!("Moving down: {lines}");

        let line = self.grid.cursor.point.line + lines;
        let column = self.grid.cursor.point.column;
        self.goto(line.0, column.0)
    }

    #[inline]
    fn move_forward(&mut self, cols: usize) {
        trace!("Moving forward: {cols}");
        let last_column = cmp::min(self.grid.cursor.point.column + cols, self.last_column());

        let cursor_line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(cursor_line, self.grid.cursor.point.column.0, last_column.0);

        self.grid.cursor.point.column = last_column;
        self.grid.cursor.input_needs_wrap = false;
    }

    #[inline]
    fn move_backward(&mut self, cols: usize) {
        trace!("Moving backward: {cols}");
        let column = self.grid.cursor.point.column.saturating_sub(cols);

        let cursor_line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(cursor_line, column, self.grid.cursor.point.column.0);

        self.grid.cursor.point.column = Column(column);
        self.grid.cursor.input_needs_wrap = false;
    }

    #[inline]
    fn identify_terminal(&mut self, intermediate: Option<char>) {
        match intermediate {
            None => {
                trace!("Reporting primary device attributes");
                // ZESTFUL FORK: `\x1b[?6c` upstream, `\x1b[?62;c` here.
                //
                // THIS IS A COMPATIBILITY CHOICE AND NOT A CONFORMANCE CLAIM.
                // `62` is what kitty answers. It is here because a
                // PARAMETERLESS primary DA is not accepted by every client:
                // `kitten icat` waits for a reply it can parse, does not
                // accept `\x1b[?6c` as one, and exits with "Timed out waiting
                // for a response from the terminal". Measured against the real
                // client with the graphics protocol fully working and every
                // capability probe answered `OK`, so it is the DA and nothing
                // downstream of it; reproduced by capturing this very byte
                // string off a live pane and replaying it at the client. Any
                // answer containing a `;` was accepted.
                //
                // `62` NAMES VT220. NOBODY ENUMERATED THIS TERMINAL'S VT220
                // CONFORMANCE AND THIS LINE IS NOT THE OUTPUT OF AN AUDIT. It
                // was chosen so that a DA answer PARSES at clients which
                // reject a parameterless one, and the cost of saying VT220
                // without having audited VT220 was put to the repository owner
                // and accepted knowingly. Documenting it as a capability claim
                // would be the same defect as documenting a safety margin as a
                // measurement.
                //
                // Upstream alacritty has the same interop hole; whether to
                // report it there is a separate, outward-facing decision.
                //
                // Pinned by `our_primary_da_answer_carries_a_parameter` in
                // zestful-terminal's `fork_surface.rs`, which drives `ESC [ c`
                // and asserts on THE BYTES EMITTED -- so bumping this crate's
                // rev backwards is a failing test rather than a silent revert.
                let text = String::from("\x1b[?62;c");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            Some('>') => {
                trace!("Reporting secondary device attributes");
                let version = version_number(env!("CARGO_PKG_VERSION"));
                let text = format!("\x1b[>0;{version};1c");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            _ => debug!("Unsupported device attributes intermediate"),
        }
    }

    #[inline]
    fn report_keyboard_mode(&mut self) {
        if !self.config.kitty_keyboard {
            return;
        }

        trace!("Reporting active keyboard mode");
        let current_mode =
            self.keyboard_mode_stack.last().unwrap_or(&KeyboardModes::NO_MODE).bits();
        let text = format!("\x1b[?{current_mode}u");
        self.event_proxy.send_event(Event::PtyWrite(text));
    }

    #[inline]
    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        if !self.config.kitty_keyboard {
            return;
        }

        trace!("Pushing `{mode:?}` keyboard mode into the stack");

        if self.keyboard_mode_stack.len() >= KEYBOARD_MODE_STACK_MAX_DEPTH {
            let removed = self.title_stack.remove(0);
            trace!(
                "Removing '{removed:?}' from bottom of keyboard mode stack that exceeds its \
                 maximum depth"
            );
        }

        self.keyboard_mode_stack.push(mode);
        self.set_keyboard_mode(mode.into(), KeyboardModesApplyBehavior::Replace);
    }

    #[inline]
    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        if !self.config.kitty_keyboard {
            return;
        }

        trace!("Attempting to pop {to_pop} keyboard modes from the stack");
        let new_len = self.keyboard_mode_stack.len().saturating_sub(to_pop as usize);
        self.keyboard_mode_stack.truncate(new_len);

        // Reload active mode.
        let mode = self.keyboard_mode_stack.last().copied().unwrap_or(KeyboardModes::NO_MODE);
        self.set_keyboard_mode(mode.into(), KeyboardModesApplyBehavior::Replace);
    }

    #[inline]
    fn set_keyboard_mode(&mut self, mode: KeyboardModes, apply: KeyboardModesApplyBehavior) {
        if !self.config.kitty_keyboard {
            return;
        }

        self.set_keyboard_mode(mode.into(), apply);
    }

    #[inline]
    fn device_status(&mut self, arg: usize) {
        trace!("Reporting device status: {arg}");
        match arg {
            5 => {
                let text = String::from("\x1b[0n");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            6 => {
                let pos = self.grid.cursor.point;
                let text = format!("\x1b[{};{}R", pos.line + 1, pos.column + 1);
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            _ => debug!("unknown device status query: {arg}"),
        };
    }

    #[inline]
    fn move_down_and_cr(&mut self, lines: usize) {
        trace!("Moving down and cr: {lines}");

        let line = self.grid.cursor.point.line + lines;
        self.goto(line.0, 0)
    }

    #[inline]
    fn move_up_and_cr(&mut self, lines: usize) {
        trace!("Moving up and cr: {lines}");

        let line = self.grid.cursor.point.line - lines;
        self.goto(line.0, 0)
    }

    /// Insert tab at cursor position.
    #[inline]
    fn put_tab(&mut self, mut count: u16) {
        // A tab after the last column is the same as a linebreak.
        if self.grid.cursor.input_needs_wrap {
            self.wrapline();
            return;
        }

        while self.grid.cursor.point.column < self.columns() && count != 0 {
            count -= 1;

            let c = self.grid.cursor.charsets[self.active_charset].map('\t');
            let cell = self.grid.cursor_cell();
            if cell.c == ' ' {
                cell.c = c;
            }

            loop {
                if (self.grid.cursor.point.column + 1) == self.columns() {
                    break;
                }

                self.grid.cursor.point.column += 1;

                if self.tabs[self.grid.cursor.point.column] {
                    break;
                }
            }
        }
    }

    /// Backspace.
    #[inline]
    fn backspace(&mut self) {
        trace!("Backspace");

        if self.grid.cursor.point.column > Column(0) {
            let line = self.grid.cursor.point.line.0 as usize;
            let column = self.grid.cursor.point.column.0;
            self.grid.cursor.point.column -= 1;
            self.grid.cursor.input_needs_wrap = false;
            self.damage.damage_line(line, column - 1, column);
        }
    }

    /// Carriage return.
    #[inline]
    fn carriage_return(&mut self) {
        trace!("Carriage return");
        let new_col = 0;
        let line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(line, new_col, self.grid.cursor.point.column.0);
        self.grid.cursor.point.column = Column(new_col);
        self.grid.cursor.input_needs_wrap = false;
    }

    /// Linefeed.
    #[inline]
    fn linefeed(&mut self) {
        if let Some(observer) = &mut self.parser_observer {
            observer(ParserObservation::LineFeed);
        }
        self.advance_line();
    }

    /// Set current position as a tabstop.
    #[inline]
    fn bell(&mut self) {
        trace!("Bell");
        self.event_proxy.send_event(Event::Bell);
    }

    #[inline]
    fn substitute(&mut self) {
        trace!("[unimplemented] Substitute");
    }

    /// Run LF/NL.
    ///
    /// LF/NL mode has some interesting history. According to ECMA-48 4th
    /// edition, in LINE FEED mode,
    ///
    /// > The execution of the formatter functions LINE FEED (LF), FORM FEED
    /// > (FF), LINE TABULATION (VT) cause only movement of the active position in
    /// > the direction of the line progression.
    ///
    /// In NEW LINE mode,
    ///
    /// > The execution of the formatter functions LINE FEED (LF), FORM FEED
    /// > (FF), LINE TABULATION (VT) cause movement to the line home position on
    /// > the following line, the following form, etc. In the case of LF this is
    /// > referred to as the New Line (NL) option.
    ///
    /// Additionally, ECMA-48 4th edition says that this option is deprecated.
    /// ECMA-48 5th edition only mentions this option (without explanation)
    /// saying that it's been removed.
    ///
    /// As an emulator, we need to support it since applications may still rely
    /// on it.
    #[inline]
    fn newline(&mut self) {
        self.linefeed();

        if self.mode.contains(TermMode::LINE_FEED_NEW_LINE) {
            self.carriage_return();
        }
    }

    #[inline]
    fn set_horizontal_tabstop(&mut self) {
        trace!("Setting horizontal tabstop");
        self.tabs[self.grid.cursor.point.column] = true;
    }

    #[inline]
    fn scroll_up(&mut self, lines: usize) {
        let origin = self.scroll_region.start;
        self.scroll_up_relative(origin, lines);
    }

    #[inline]
    fn scroll_down(&mut self, lines: usize) {
        let origin = self.scroll_region.start;
        self.scroll_down_relative(origin, lines);
    }

    #[inline]
    fn insert_blank_lines(&mut self, lines: usize) {
        trace!("Inserting blank {lines} lines");

        let origin = self.grid.cursor.point.line;
        if self.scroll_region.contains(&origin) {
            self.scroll_down_relative(origin, lines);
        }
    }

    #[inline]
    fn delete_lines(&mut self, lines: usize) {
        let origin = self.grid.cursor.point.line;
        let lines = cmp::min(self.screen_lines() - origin.0 as usize, lines);

        trace!("Deleting {lines} lines");

        if lines > 0 && self.scroll_region.contains(&origin) {
            self.scroll_up_relative(origin, lines);
        }
    }

    #[inline]
    fn erase_chars(&mut self, count: usize) {
        let cursor = &self.grid.cursor;

        trace!("Erasing chars: count={}, col={}", count, cursor.point.column);

        let start = cursor.point.column;
        let end = cmp::min(start + count, Column(self.columns()));

        // Cleared cells have current background color set.
        let bg = self.grid.cursor.template.bg;
        let line = cursor.point.line;
        self.damage.damage_line(line.0 as usize, start.0, end.0);
        let row = &mut self.grid[line];
        for cell in &mut row[start..end] {
            *cell = bg.into();
        }
    }

    #[inline]
    fn delete_chars(&mut self, count: usize) {
        let columns = self.columns();
        let cursor = &self.grid.cursor;
        let bg = cursor.template.bg;

        // Ensure deleting within terminal bounds.
        let count = cmp::min(count, columns);

        let start = cursor.point.column.0;
        let end = cmp::min(start + count, columns - 1);
        let num_cells = columns - end;

        let line = cursor.point.line;
        self.damage.damage_line(line.0 as usize, 0, self.columns() - 1);
        let row = &mut self.grid[line][..];

        for offset in 0..num_cells {
            row.swap(start + offset, end + offset);
        }

        // Clear last `count` cells in the row. If deleting 1 char, need to delete
        // 1 cell.
        let end = columns - count;
        for cell in &mut row[end..] {
            *cell = bg.into();
        }
    }

    #[inline]
    fn move_backward_tabs(&mut self, count: u16) {
        trace!("Moving backward {count} tabs");

        let old_col = self.grid.cursor.point.column.0;
        for _ in 0..count {
            let mut col = self.grid.cursor.point.column;

            if col == 0 {
                break;
            }

            for i in (0..(col.0)).rev() {
                if self.tabs[index::Column(i)] {
                    col = index::Column(i);
                    break;
                }
            }
            self.grid.cursor.point.column = col;
        }

        let line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(line, self.grid.cursor.point.column.0, old_col);
    }

    #[inline]
    fn move_forward_tabs(&mut self, count: u16) {
        trace!("Moving forward {count} tabs");

        let num_cols = self.columns();
        let old_col = self.grid.cursor.point.column.0;
        for _ in 0..count {
            let mut col = self.grid.cursor.point.column;

            if col == num_cols - 1 {
                break;
            }

            for i in col.0 + 1..num_cols {
                col = index::Column(i);
                if self.tabs[col] {
                    break;
                }
            }

            self.grid.cursor.point.column = col;
        }

        let line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(line, old_col, self.grid.cursor.point.column.0);
    }

    #[inline]
    fn save_cursor_position(&mut self) {
        trace!("Saving cursor position");

        self.grid.saved_cursor = self.grid.cursor.clone();
    }

    #[inline]
    fn restore_cursor_position(&mut self) {
        trace!("Restoring cursor position");

        self.damage_cursor();
        self.grid.cursor = self.grid.saved_cursor.clone();
        self.damage_cursor();
    }

    #[inline]
    fn clear_line(&mut self, mode: ansi::LineClearMode) {
        trace!("Clearing line: {mode:?}");

        let cursor = &self.grid.cursor;
        let bg = cursor.template.bg;
        let point = cursor.point;

        let (left, right) = match mode {
            ansi::LineClearMode::Right if cursor.input_needs_wrap => return,
            ansi::LineClearMode::Right => (point.column, Column(self.columns())),
            ansi::LineClearMode::Left => (Column(0), point.column + 1),
            ansi::LineClearMode::All => (Column(0), Column(self.columns())),
        };

        self.damage.damage_line(point.line.0 as usize, left.0, right.0 - 1);

        let row = &mut self.grid[point.line];
        for cell in &mut row[left..right] {
            *cell = bg.into();
        }

        let range = self.grid.cursor.point.line..=self.grid.cursor.point.line;
        self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
    }

    /// Set the indexed color value.
    #[inline]
    fn set_color(&mut self, index: usize, color: Rgb) {
        trace!("Setting color[{index}] = {color:?}");

        // Damage terminal if the color changed and it's not the cursor.
        if index != NamedColor::Cursor as usize && self.colors[index] != Some(color) {
            self.mark_fully_damaged();
        }

        self.colors[index] = Some(color);
    }

    /// Respond to a color query escape sequence.
    #[inline]
    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        trace!("Requested write of escape sequence for color code {prefix}: color[{index}]");

        let terminator = terminator.to_owned();
        self.event_proxy.send_event(Event::ColorRequest(
            index,
            Arc::new(move |color| {
                format!(
                    "\x1b]{};rgb:{1:02x}{1:02x}/{2:02x}{2:02x}/{3:02x}{3:02x}{4}",
                    prefix, color.r, color.g, color.b, terminator
                )
            }),
        ));
    }

    /// Reset the indexed color to original value.
    #[inline]
    fn reset_color(&mut self, index: usize) {
        trace!("Resetting color[{index}]");

        // Damage terminal if the color changed and it's not the cursor.
        if index != NamedColor::Cursor as usize && self.colors[index].is_some() {
            self.mark_fully_damaged();
        }

        self.colors[index] = None;
    }

    /// Store data into clipboard.
    #[inline]
    fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]) {
        if !matches!(self.config.osc52, Osc52::OnlyCopy | Osc52::CopyPaste) {
            debug!("Denied osc52 store");
            return;
        }

        let clipboard_type = match clipboard {
            b'c' => ClipboardType::Clipboard,
            b'p' | b's' => ClipboardType::Selection,
            _ => return,
        };

        if let Ok(bytes) = Base64.decode(base64) {
            if let Ok(text) = String::from_utf8(bytes) {
                self.event_proxy.send_event(Event::ClipboardStore(clipboard_type, text));
            }
        }
    }

    /// Load data from clipboard.
    #[inline]
    fn clipboard_load(&mut self, clipboard: u8, terminator: &str) {
        if !matches!(self.config.osc52, Osc52::OnlyPaste | Osc52::CopyPaste) {
            debug!("Denied osc52 load");
            return;
        }

        let clipboard_type = match clipboard {
            b'c' => ClipboardType::Clipboard,
            b'p' | b's' => ClipboardType::Selection,
            _ => return,
        };

        let terminator = terminator.to_owned();

        self.event_proxy.send_event(Event::ClipboardLoad(
            clipboard_type,
            Arc::new(move |text| {
                let base64 = Base64.encode(text);
                format!("\x1b]52;{};{}{}", clipboard as char, base64, terminator)
            }),
        ));
    }

    #[inline]
    fn clear_screen(&mut self, mode: ansi::ClearMode) {
        trace!("Clearing screen: {mode:?}");
        if let Some(observer) = &mut self.parser_observer {
            observer(ParserObservation::ClearScreen(mode));
        }
        // zestful: the MODE is carried, never collapsed to "erased". The
        // graphics protocol clears images on ED 2 but not on ED 0 or ED 1, so a
        // consumer told only that the screen was erased cannot implement that
        // rule -- and a test of it could not fail.
        self.graphics_events.push(GraphicsEvent::ClearScreen { mode });
        let bg = self.grid.cursor.template.bg;

        let screen_lines = self.screen_lines();

        match mode {
            ansi::ClearMode::Above => {
                let cursor = self.grid.cursor.point;

                // If clearing more than one line.
                if cursor.line > 1 {
                    // Fully clear all lines before the current line.
                    self.grid.reset_region(..cursor.line);
                }

                // Clear up to the current column in the current line.
                let end = cmp::min(cursor.column + 1, Column(self.columns()));
                for cell in &mut self.grid[cursor.line][..end] {
                    *cell = bg.into();
                }

                let range = Line(0)..=cursor.line;
                self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
            },
            ansi::ClearMode::Below => {
                let cursor = self.grid.cursor.point;
                for cell in &mut self.grid[cursor.line][cursor.column..] {
                    *cell = bg.into();
                }

                if (cursor.line.0 as usize) < screen_lines - 1 {
                    self.grid.reset_region((cursor.line + 1)..);
                }

                let range = cursor.line..Line(screen_lines as i32);
                self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
            },
            ansi::ClearMode::All => {
                if self.mode.contains(TermMode::ALT_SCREEN) {
                    self.grid.reset_region(..);
                } else {
                    let old_offset = self.grid.display_offset();

                    self.grid.clear_viewport();

                    // Compute number of lines scrolled by clearing the viewport.
                    let lines = self.grid.display_offset().saturating_sub(old_offset);

                    self.vi_mode_cursor.point.line =
                        (self.vi_mode_cursor.point.line - lines).grid_clamp(self, Boundary::Grid);
                }

                self.selection = None;
            },
            ansi::ClearMode::Saved if self.history_size() > 0 => {
                self.grid.clear_history();

                self.vi_mode_cursor.point.line =
                    self.vi_mode_cursor.point.line.grid_clamp(self, Boundary::Cursor);

                self.selection = self.selection.take().filter(|s| !s.intersects_range(..Line(0)));
            },
            // We have no history to clear.
            ansi::ClearMode::Saved => (),
        }

        self.mark_fully_damaged();

        // The other modes leave pictures alone, and programs send them often.
        if matches!(mode, ansi::ClearMode::All) {
            self.run_apc_hook();
        }
    }

    #[inline]
    fn clear_tabs(&mut self, mode: ansi::TabulationClearMode) {
        trace!("Clearing tabs: {mode:?}");
        match mode {
            ansi::TabulationClearMode::Current => {
                self.tabs[self.grid.cursor.point.column] = false;
            },
            ansi::TabulationClearMode::All => {
                self.tabs.clear_all();
            },
        }
    }

    /// Reset all important fields in the term struct.
    #[inline]
    fn reset_state(&mut self) {
        if let Some(observer) = &mut self.parser_observer {
            observer(ParserObservation::Reset);
        }
        // zestful: RIS discards every image. Pushed BEFORE the reset so it is
        // ordered against any APC earlier in the same read.
        self.graphics_events.push(GraphicsEvent::Reset);
        if self.mode.contains(TermMode::ALT_SCREEN) {
            mem::swap(&mut self.grid, &mut self.inactive_grid);
        }
        self.active_charset = Default::default();
        self.cursor_style = None;
        self.grid.reset();
        self.inactive_grid.reset();
        self.scroll_region = Line(0)..Line(self.screen_lines() as i32);
        self.tabs = TabStops::new(self.columns());
        self.title_stack = Vec::new();
        if self.title.take().is_some() && self.queue_osc_titles {
            self.push_osc_output(OscOutput::TitleChanged(None));
        }
        self.selection = None;
        self.vi_mode_cursor = Default::default();
        self.keyboard_mode_stack = Default::default();
        self.inactive_keyboard_mode_stack = Default::default();
        self.color_scheme_reports = false;
        self.sgr_pixel_mouse = false;

        // Preserve vi mode across resets.
        self.mode &= TermMode::VI;
        self.mode.insert(TermMode::default());

        self.event_proxy.send_event(Event::CursorBlinkingChange);
        self.mark_fully_damaged();
        self.run_apc_hook();
    }

    #[inline]
    fn reverse_index(&mut self) {
        trace!("Reversing index");
        // If cursor is at the top.
        if self.grid.cursor.point.line == self.scroll_region.start {
            self.scroll_down(1);
        } else {
            self.damage_cursor();
            self.grid.cursor.point.line = cmp::max(self.grid.cursor.point.line - 1, Line(0));
            self.damage_cursor();
        }
    }

    #[inline]
    fn set_hyperlink(&mut self, hyperlink: Option<Hyperlink>) {
        trace!("Setting hyperlink: {hyperlink:?}");
        self.grid.cursor.template.set_hyperlink(hyperlink.map(|e| e.into()));
    }

    /// Set a terminal attribute.
    #[inline]
    fn terminal_attribute(&mut self, attr: Attr) {
        trace!("Setting attribute: {attr:?}");
        let cursor = &mut self.grid.cursor;
        match attr {
            Attr::Foreground(color) => cursor.template.fg = color,
            Attr::Background(color) => cursor.template.bg = color,
            Attr::UnderlineColor(color) => cursor.template.set_underline_color(color),
            Attr::Reset => {
                cursor.template.fg = Color::Named(NamedColor::Foreground);
                cursor.template.bg = Color::Named(NamedColor::Background);
                cursor.template.flags = Flags::empty();
                cursor.template.set_underline_color(None);
            },
            Attr::Reverse => cursor.template.flags.insert(Flags::INVERSE),
            Attr::CancelReverse => cursor.template.flags.remove(Flags::INVERSE),
            Attr::Bold => cursor.template.flags.insert(Flags::BOLD),
            Attr::CancelBold => cursor.template.flags.remove(Flags::BOLD),
            Attr::Dim => cursor.template.flags.insert(Flags::DIM),
            Attr::CancelBoldDim => cursor.template.flags.remove(Flags::BOLD | Flags::DIM),
            Attr::Italic => cursor.template.flags.insert(Flags::ITALIC),
            Attr::CancelItalic => cursor.template.flags.remove(Flags::ITALIC),
            Attr::Underline => {
                cursor.template.flags.remove(Flags::ALL_UNDERLINES);
                cursor.template.flags.insert(Flags::UNDERLINE);
            },
            Attr::DoubleUnderline => {
                cursor.template.flags.remove(Flags::ALL_UNDERLINES);
                cursor.template.flags.insert(Flags::DOUBLE_UNDERLINE);
            },
            Attr::Undercurl => {
                cursor.template.flags.remove(Flags::ALL_UNDERLINES);
                cursor.template.flags.insert(Flags::UNDERCURL);
            },
            Attr::DottedUnderline => {
                cursor.template.flags.remove(Flags::ALL_UNDERLINES);
                cursor.template.flags.insert(Flags::DOTTED_UNDERLINE);
            },
            Attr::DashedUnderline => {
                cursor.template.flags.remove(Flags::ALL_UNDERLINES);
                cursor.template.flags.insert(Flags::DASHED_UNDERLINE);
            },
            Attr::CancelUnderline => cursor.template.flags.remove(Flags::ALL_UNDERLINES),
            Attr::Hidden => cursor.template.flags.insert(Flags::HIDDEN),
            Attr::CancelHidden => cursor.template.flags.remove(Flags::HIDDEN),
            Attr::Strike => cursor.template.flags.insert(Flags::STRIKEOUT),
            Attr::CancelStrike => cursor.template.flags.remove(Flags::STRIKEOUT),
            _ => {
                debug!("Term got unhandled attr: {attr:?}");
            },
        }
    }

    #[inline]
    fn set_private_mode(&mut self, mode: PrivateMode) {
        let mode = match mode {
            PrivateMode::Named(mode) => mode,
            PrivateMode::Unknown(COLOR_SCHEME_REPORTS) => {
                self.color_scheme_reports = true;
                return;
            },
            PrivateMode::Unknown(SGR_PIXEL_MOUSE) => {
                self.sgr_pixel_mouse = true;
                return;
            },
            PrivateMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in set_private_mode");
                return;
            },
        };

        trace!("Setting private mode: {mode:?}");
        match mode {
            NamedPrivateMode::UrgencyHints => self.mode.insert(TermMode::URGENCY_HINTS),
            NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                if !self.mode.contains(TermMode::ALT_SCREEN) {
                    self.swap_alt();
                }
            },
            NamedPrivateMode::ShowCursor => self.mode.insert(TermMode::SHOW_CURSOR),
            NamedPrivateMode::CursorKeys => self.mode.insert(TermMode::APP_CURSOR),
            // Mouse protocols are mutually exclusive.
            NamedPrivateMode::ReportMouseClicks => {
                self.mode.remove(TermMode::MOUSE_MODE);
                self.mode.insert(TermMode::MOUSE_REPORT_CLICK);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportCellMouseMotion => {
                self.mode.remove(TermMode::MOUSE_MODE);
                self.mode.insert(TermMode::MOUSE_DRAG);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportAllMouseMotion => {
                self.mode.remove(TermMode::MOUSE_MODE);
                self.mode.insert(TermMode::MOUSE_MOTION);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportFocusInOut => self.mode.insert(TermMode::FOCUS_IN_OUT),
            NamedPrivateMode::BracketedPaste => self.mode.insert(TermMode::BRACKETED_PASTE),
            // Mouse encodings are mutually exclusive.
            NamedPrivateMode::SgrMouse => {
                self.mode.remove(TermMode::UTF8_MOUSE);
                self.mode.insert(TermMode::SGR_MOUSE);
            },
            NamedPrivateMode::Utf8Mouse => {
                self.mode.remove(TermMode::SGR_MOUSE);
                self.mode.insert(TermMode::UTF8_MOUSE);
            },
            NamedPrivateMode::AlternateScroll => self.mode.insert(TermMode::ALTERNATE_SCROLL),
            NamedPrivateMode::LineWrap => self.mode.insert(TermMode::LINE_WRAP),
            NamedPrivateMode::Origin => {
                self.mode.insert(TermMode::ORIGIN);
                self.goto(0, 0);
            },
            NamedPrivateMode::ColumnMode => self.deccolm(),
            NamedPrivateMode::BlinkingCursor => {
                let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
                style.blinking = true;
                self.event_proxy.send_event(Event::CursorBlinkingChange);
            },
            NamedPrivateMode::SyncUpdate => (),
        }
    }

    #[inline]
    fn unset_private_mode(&mut self, mode: PrivateMode) {
        let mode = match mode {
            PrivateMode::Named(mode) => mode,
            PrivateMode::Unknown(COLOR_SCHEME_REPORTS) => {
                self.color_scheme_reports = false;
                return;
            },
            PrivateMode::Unknown(SGR_PIXEL_MOUSE) => {
                self.sgr_pixel_mouse = false;
                return;
            },
            PrivateMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in unset_private_mode");
                return;
            },
        };

        trace!("Unsetting private mode: {mode:?}");
        match mode {
            NamedPrivateMode::UrgencyHints => self.mode.remove(TermMode::URGENCY_HINTS),
            NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                if self.mode.contains(TermMode::ALT_SCREEN) {
                    self.swap_alt();
                }
            },
            NamedPrivateMode::ShowCursor => self.mode.remove(TermMode::SHOW_CURSOR),
            NamedPrivateMode::CursorKeys => self.mode.remove(TermMode::APP_CURSOR),
            NamedPrivateMode::ReportMouseClicks => {
                self.mode.remove(TermMode::MOUSE_REPORT_CLICK);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportCellMouseMotion => {
                self.mode.remove(TermMode::MOUSE_DRAG);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportAllMouseMotion => {
                self.mode.remove(TermMode::MOUSE_MOTION);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportFocusInOut => self.mode.remove(TermMode::FOCUS_IN_OUT),
            NamedPrivateMode::BracketedPaste => self.mode.remove(TermMode::BRACKETED_PASTE),
            NamedPrivateMode::SgrMouse => self.mode.remove(TermMode::SGR_MOUSE),
            NamedPrivateMode::Utf8Mouse => self.mode.remove(TermMode::UTF8_MOUSE),
            NamedPrivateMode::AlternateScroll => self.mode.remove(TermMode::ALTERNATE_SCROLL),
            NamedPrivateMode::LineWrap => self.mode.remove(TermMode::LINE_WRAP),
            NamedPrivateMode::Origin => self.mode.remove(TermMode::ORIGIN),
            NamedPrivateMode::ColumnMode => self.deccolm(),
            NamedPrivateMode::BlinkingCursor => {
                let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
                style.blinking = false;
                self.event_proxy.send_event(Event::CursorBlinkingChange);
            },
            NamedPrivateMode::SyncUpdate => (),
        }
    }

    #[inline]
    fn report_private_mode(&mut self, mode: PrivateMode) {
        trace!("Reporting private mode {mode:?}");
        let state = match mode {
            PrivateMode::Named(mode) => match mode {
                NamedPrivateMode::CursorKeys => self.mode.contains(TermMode::APP_CURSOR).into(),
                NamedPrivateMode::Origin => self.mode.contains(TermMode::ORIGIN).into(),
                NamedPrivateMode::LineWrap => self.mode.contains(TermMode::LINE_WRAP).into(),
                NamedPrivateMode::BlinkingCursor => {
                    let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
                    style.blinking.into()
                },
                NamedPrivateMode::ShowCursor => self.mode.contains(TermMode::SHOW_CURSOR).into(),
                NamedPrivateMode::ReportMouseClicks => {
                    self.mode.contains(TermMode::MOUSE_REPORT_CLICK).into()
                },
                NamedPrivateMode::ReportCellMouseMotion => {
                    self.mode.contains(TermMode::MOUSE_DRAG).into()
                },
                NamedPrivateMode::ReportAllMouseMotion => {
                    self.mode.contains(TermMode::MOUSE_MOTION).into()
                },
                NamedPrivateMode::ReportFocusInOut => {
                    self.mode.contains(TermMode::FOCUS_IN_OUT).into()
                },
                NamedPrivateMode::Utf8Mouse => self.mode.contains(TermMode::UTF8_MOUSE).into(),
                NamedPrivateMode::SgrMouse => self.mode.contains(TermMode::SGR_MOUSE).into(),
                NamedPrivateMode::AlternateScroll => {
                    self.mode.contains(TermMode::ALTERNATE_SCROLL).into()
                },
                NamedPrivateMode::UrgencyHints => {
                    self.mode.contains(TermMode::URGENCY_HINTS).into()
                },
                NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                    self.mode.contains(TermMode::ALT_SCREEN).into()
                },
                NamedPrivateMode::BracketedPaste => {
                    self.mode.contains(TermMode::BRACKETED_PASTE).into()
                },
                NamedPrivateMode::SyncUpdate => ModeState::Reset,
                NamedPrivateMode::ColumnMode => ModeState::NotSupported,
            },
            PrivateMode::Unknown(COLOR_SCHEME_REPORTS) => self.color_scheme_reports.into(),
            PrivateMode::Unknown(SGR_PIXEL_MOUSE) => self.sgr_pixel_mouse.into(),
            PrivateMode::Unknown(_) => ModeState::NotSupported,
        };

        self.event_proxy.send_event(Event::PtyWrite(format!(
            "\x1b[?{};{}$y",
            mode.raw(),
            state as u8,
        )));
    }

    #[inline]
    fn set_mode(&mut self, mode: ansi::Mode) {
        let mode = match mode {
            ansi::Mode::Named(mode) => mode,
            ansi::Mode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in set_mode");
                return;
            },
        };

        trace!("Setting public mode: {mode:?}");
        match mode {
            NamedMode::Insert => self.mode.insert(TermMode::INSERT),
            NamedMode::LineFeedNewLine => self.mode.insert(TermMode::LINE_FEED_NEW_LINE),
        }
    }

    #[inline]
    fn unset_mode(&mut self, mode: ansi::Mode) {
        let mode = match mode {
            ansi::Mode::Named(mode) => mode,
            ansi::Mode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in unset_mode");
                return;
            },
        };

        trace!("Setting public mode: {mode:?}");
        match mode {
            NamedMode::Insert => {
                self.mode.remove(TermMode::INSERT);
                self.mark_fully_damaged();
            },
            NamedMode::LineFeedNewLine => self.mode.remove(TermMode::LINE_FEED_NEW_LINE),
        }
    }

    #[inline]
    fn report_mode(&mut self, mode: ansi::Mode) {
        trace!("Reporting mode {mode:?}");
        let state = match mode {
            ansi::Mode::Named(mode) => match mode {
                NamedMode::Insert => self.mode.contains(TermMode::INSERT).into(),
                NamedMode::LineFeedNewLine => {
                    self.mode.contains(TermMode::LINE_FEED_NEW_LINE).into()
                },
            },
            ansi::Mode::Unknown(_) => ModeState::NotSupported,
        };

        self.event_proxy.send_event(Event::PtyWrite(format!(
            "\x1b[{};{}$y",
            mode.raw(),
            state as u8,
        )));
    }

    #[inline]
    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        // Fallback to the last line as default.
        let bottom = bottom.unwrap_or_else(|| self.screen_lines());

        // A region which starts below the screen would be left empty by the
        // clamping below, so it is ignored as a reversed one is.
        if top >= bottom || top > self.screen_lines() {
            debug!("Invalid scrolling region: ({top};{bottom})");
            return;
        }

        // Bottom should be included in the range, but range end is not
        // usually included. One option would be to use an inclusive
        // range, but instead we just let the open range end be 1
        // higher.
        let start = Line(top as i32 - 1);
        let end = Line(bottom as i32);

        trace!("Setting scrolling region: ({start};{end})");

        let screen_lines = Line(self.screen_lines() as i32);
        self.scroll_region.start = cmp::min(start, screen_lines);
        self.scroll_region.end = cmp::min(end, screen_lines);
        self.goto(0, 0);
    }

    #[inline]
    fn set_keypad_application_mode(&mut self) {
        trace!("Setting keypad application mode");
        self.mode.insert(TermMode::APP_KEYPAD);
    }

    #[inline]
    fn unset_keypad_application_mode(&mut self) {
        trace!("Unsetting keypad application mode");
        self.mode.remove(TermMode::APP_KEYPAD);
    }

    #[inline]
    fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset) {
        trace!("Configuring charset {index:?} as {charset:?}");
        self.grid.cursor.charsets[index] = charset;
    }

    #[inline]
    fn set_active_charset(&mut self, index: CharsetIndex) {
        trace!("Setting active charset {index:?}");
        self.active_charset = index;
    }

    #[inline]
    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        trace!("Setting cursor style {style:?}");
        self.cursor_style = style;

        // Notify UI about blinking changes.
        self.event_proxy.send_event(Event::CursorBlinkingChange);
    }

    #[inline]
    fn set_cursor_shape(&mut self, shape: CursorShape) {
        trace!("Setting cursor shape {shape:?}");

        let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
        style.shape = shape;
    }

    #[inline]
    fn set_title(&mut self, title: Option<String>) {
        trace!("Setting title to '{title:?}'");

        if self.queue_osc_titles && self.title != title {
            self.push_osc_output(OscOutput::TitleChanged(title.clone()));
        }
        self.title.clone_from(&title);

        let title_event = match title {
            Some(title) => Event::Title(title),
            None => Event::ResetTitle,
        };

        self.event_proxy.send_event(title_event);
    }

    #[inline]
    fn push_title(&mut self) {
        trace!("Pushing '{:?}' onto title stack", self.title);

        if self.title_stack.len() >= TITLE_STACK_MAX_DEPTH {
            let removed = self.title_stack.remove(0);
            trace!(
                "Removing '{removed:?}' from bottom of title stack that exceeds its maximum depth"
            );
        }

        self.title_stack.push(self.title.clone());
    }

    #[inline]
    fn pop_title(&mut self) {
        trace!("Attempting to pop title from stack...");

        if let Some(popped) = self.title_stack.pop() {
            trace!("Title '{popped:?}' popped from stack");
            self.set_title(popped);
        }
    }

    #[inline]
    fn text_area_size_pixels(&mut self) {
        self.event_proxy.send_event(Event::TextAreaSizeRequest(Arc::new(move |window_size| {
            let height = window_size.num_lines * window_size.cell_height;
            let width = window_size.num_cols * window_size.cell_width;
            format!("\x1b[4;{height};{width}t")
        })));
    }

    #[inline]
    fn text_area_size_chars(&mut self) {
        let text = format!("\x1b[8;{};{}t", self.screen_lines(), self.columns());
        self.event_proxy.send_event(Event::PtyWrite(text));
    }

    /// XTWINOPS 16: one cell's size in pixels, `CSI 6 ; height ; width t`.
    ///
    /// The same event as 14's, with a different formatter: the event carries
    /// the report to make from the host's `WindowSize`, so a host that answers
    /// `TextAreaSizeRequest` answers this with no change (zestful addition).
    #[inline]
    fn cell_size_pixels(&mut self) {
        self.event_proxy.send_event(Event::TextAreaSizeRequest(Arc::new(move |window_size| {
            format!("\x1b[6;{};{}t", window_size.cell_height, window_size.cell_width)
        })));
    }

    /// `CSI ? 996 n`, the colour-scheme query (**zestful addition**). Answered
    /// `CSI ? 997 ; 1 n` for dark and `CSI ? 997 ; 2 n` for light, and not at
    /// all before the embedder has said which: a guess would be a wrong answer
    /// half the time.
    #[inline]
    fn private_device_status(&mut self, arg: usize) {
        match arg {
            996 => self.report_color_scheme(),
            _ => debug!("unknown private device status query: {arg}"),
        }
    }
}

/// The DEC private mode that turns colour-scheme change reports on
/// (**zestful addition**). vte has no name for it, so it arrives as
/// `PrivateMode::Unknown(2031)`.
const COLOR_SCHEME_REPORTS: u16 = 2031;

/// The DEC private mode that asks for SGR mouse reports in pixels rather than
/// cells, xterm's SGR-Pixels (**zestful addition**). vte has no name for it,
/// so it arrives as `PrivateMode::Unknown(1016)`.
const SGR_PIXEL_MOUSE: u16 = 1016;

/// Whether the embedder draws light or dark (**zestful addition**).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "checkpoint", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorScheme {
    Dark,
    Light,
}

/// The state of the [`Mode`] and [`PrivateMode`].
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
enum ModeState {
    /// The mode is not supported.
    NotSupported = 0,
    /// The mode is currently set.
    Set = 1,
    /// The mode is currently not set.
    Reset = 2,
}

impl From<bool> for ModeState {
    fn from(value: bool) -> Self {
        if value { Self::Set } else { Self::Reset }
    }
}

/// Terminal version for escape sequence reports.
///
/// This returns the current terminal version as a unique number based on alacritty_terminal's
/// semver version. The different versions are padded to ensure that a higher semver version will
/// always report a higher version number.
fn version_number(mut version: &str) -> usize {
    if let Some(separator) = version.rfind('-') {
        version = &version[..separator];
    }

    let mut version_number = 0;

    let semver_versions = version.split('.');
    for (i, semver_version) in semver_versions.rev().enumerate() {
        let semver_number = semver_version.parse::<usize>().unwrap_or(0);
        version_number += usize::pow(100, i as u32) * semver_number;
    }

    version_number
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardType {
    Clipboard,
    Selection,
}

struct TabStops {
    tabs: Vec<bool>,
}

impl TabStops {
    #[inline]
    fn new(columns: usize) -> TabStops {
        TabStops { tabs: (0..columns).map(|i| i % INITIAL_TABSTOPS == 0).collect() }
    }

    /// Remove all tabstops.
    #[inline]
    fn clear_all(&mut self) {
        unsafe {
            ptr::write_bytes(self.tabs.as_mut_ptr(), 0, self.tabs.len());
        }
    }

    /// Increase tabstop capacity.
    #[inline]
    fn resize(&mut self, columns: usize) {
        let mut index = self.tabs.len();
        self.tabs.resize_with(columns, || {
            let is_tabstop = index % INITIAL_TABSTOPS == 0;
            index += 1;
            is_tabstop
        });
    }
}

impl Index<Column> for TabStops {
    type Output = bool;

    fn index(&self, index: Column) -> &bool {
        &self.tabs[index.0]
    }
}

impl IndexMut<Column> for TabStops {
    fn index_mut(&mut self, index: Column) -> &mut bool {
        self.tabs.index_mut(index.0)
    }
}

/// Terminal cursor rendering information.
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct RenderableCursor {
    pub shape: CursorShape,
    pub point: Point,
}

impl RenderableCursor {
    fn new<T>(term: &Term<T>) -> Self {
        // Cursor position.
        let vi_mode = term.mode().contains(TermMode::VI);
        let mut point = if vi_mode { term.vi_mode_cursor.point } else { term.grid.cursor.point };
        if term.grid[point].flags.contains(Flags::WIDE_CHAR_SPACER) {
            point.column -= 1;
        }

        // Cursor shape.
        let shape = if !vi_mode && !term.mode().contains(TermMode::SHOW_CURSOR) {
            CursorShape::Hidden
        } else {
            term.cursor_style().shape
        };

        Self { shape, point }
    }
}

/// Visible terminal content.
///
/// This contains all content required to render the current terminal view.
pub struct RenderableContent<'a> {
    pub display_iter: GridIterator<'a, Cell>,
    pub selection: Option<SelectionRange>,
    pub cursor: RenderableCursor,
    pub display_offset: usize,
    pub colors: &'a color::Colors,
    pub mode: TermMode,
}

impl<'a> RenderableContent<'a> {
    fn new<T>(term: &'a Term<T>) -> Self {
        Self {
            display_iter: term.grid().display_iter(),
            display_offset: term.grid().display_offset(),
            cursor: RenderableCursor::new(term),
            selection: term.selection.as_ref().and_then(|s| s.to_range(term)),
            colors: &term.colors,
            mode: *term.mode(),
        }
    }
}

/// Terminal test helpers.
pub mod test {
    use super::*;

    #[cfg(feature = "serde")]
    use serde::{Deserialize, Serialize};

    use crate::event::VoidListener;

    #[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
    pub struct TermSize {
        pub columns: usize,
        pub screen_lines: usize,
    }

    impl TermSize {
        pub fn new(columns: usize, screen_lines: usize) -> Self {
            Self { columns, screen_lines }
        }
    }

    impl Dimensions for TermSize {
        fn total_lines(&self) -> usize {
            self.screen_lines()
        }

        fn screen_lines(&self) -> usize {
            self.screen_lines
        }

        fn columns(&self) -> usize {
            self.columns
        }
    }

    /// Construct a terminal from its content as string.
    ///
    /// A `\n` will break line and `\r\n` will break line without wrapping.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use alacritty_terminal::term::test::mock_term;
    ///
    /// // Create a terminal with the following cells:
    /// //
    /// // [h][e][l][l][o] <- WRAPLINE flag set
    /// // [:][)][ ][ ][ ]
    /// // [t][e][s][t][ ]
    /// mock_term(
    ///     "\
    ///     hello\n:)\r\ntest",
    /// );
    /// ```
    pub fn mock_term(content: &str) -> Term<VoidListener> {
        let lines: Vec<&str> = content.split('\n').collect();
        let num_cols = lines
            .iter()
            .map(|line| line.chars().filter(|c| *c != '\r').map(|c| c.width().unwrap()).sum())
            .max()
            .unwrap_or(0);

        // Create terminal with the appropriate dimensions.
        let size = TermSize::new(num_cols, lines.len());
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Fill terminal with content.
        for (line, text) in lines.iter().enumerate() {
            let line = Line(line as i32);
            if !text.ends_with('\r') && line + 1 != lines.len() {
                term.grid[line][Column(num_cols - 1)].flags.insert(Flags::WRAPLINE);
            }

            let mut index = 0;
            for c in text.chars().take_while(|c| *c != '\r') {
                term.grid[line][Column(index)].c = c;

                // Handle fullwidth characters.
                let width = c.width().unwrap();
                if width == 2 {
                    term.grid[line][Column(index)].flags.insert(Flags::WIDE_CHAR);
                    term.grid[line][Column(index + 1)].flags.insert(Flags::WIDE_CHAR_SPACER);
                }

                index += width;
            }
        }

        term
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::mem;

    use crate::event::VoidListener;
    use crate::grid::{Grid, Scroll};
    use crate::index::{Column, Point, Side};
    use crate::selection::{Selection, SelectionType};
    use crate::term::cell::{Cell, Flags};
    use crate::term::test::TermSize;
    use crate::vte::ansi::{self, CharsetIndex, Handler, StandardCharset};

    /// Records what each size request would write for one fixed window.
    struct SizeRecorder(std::rc::Rc<std::cell::RefCell<Vec<String>>>);

    impl EventListener for SizeRecorder {
        fn send_event(&self, event: Event) {
            if let Event::TextAreaSizeRequest(format) = event {
                let size = crate::event::WindowSize {
                    num_lines: 3,
                    num_cols: 10,
                    cell_width: 8,
                    cell_height: 16,
                };
                self.0.borrow_mut().push(format(size));
            }
        }
    }

    /// Records what the terminal writes back to the program.
    struct PtyRecorder(std::rc::Rc<std::cell::RefCell<Vec<String>>>);

    impl EventListener for PtyRecorder {
        fn send_event(&self, event: Event) {
            if let Event::PtyWrite(text) = event {
                self.0.borrow_mut().push(text);
            }
        }
    }

    fn drive(term: &mut Term<PtyRecorder>, bytes: &[u8]) {
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(term, bytes);
    }

    #[test]
    fn parser_observer_sees_writes_and_controls_in_order() {
        let size = TermSize::new(2, 2);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events = observed.clone();
        term.set_parser_observer(move |event| {
            let description = match event {
                ParserObservation::CellWrite { character, .. } => character.to_string(),
                ParserObservation::UnhandledOsc(params) => {
                    String::from_utf8(params[0].to_vec()).unwrap()
                },
                ParserObservation::LineFeed => "LF".into(),
                ParserObservation::ClearScreen(mode) => format!("{mode:?}"),
                ParserObservation::Reset => "RIS".into(),
            };
            events.lock().unwrap().push(description);
        });
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"abcd\x1b]7501;test\x07e\r\n\x1b[2J\x1b[3J\x1bc");
        assert_eq!(
            *observed.lock().unwrap(),
            ["a", "b", "c", "d", "7501", "e", "LF", "All", "Saved", "RIS"]
        );
        assert_eq!(term.take_unhandled_oscs()[0].params[0], b"7501");
    }

    /// Neovim's undercurl probe, byte for byte, gets the reply Neovim matches
    /// (`1$r0;4:3m`), and SGR state is reported in full: styles, the three
    /// colour forms and the underline colour (zestful addition, ZT-1855).
    #[test]
    fn decrqss_reports_sgr_the_way_neovim_reads_it() {
        let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, PtyRecorder(wrote.clone()));

        drive(&mut term, b"\x1b[0m\x1b[4:3m\x1bP$qm\x1b\\");
        drive(&mut term, b"\x1b[0m\x1bP$qm\x1b\\");
        drive(&mut term, b"\x1b[1;3;4:5;7;31;102;58:2::1:2:3m\x1bP$qm\x1b\\");
        drive(&mut term, b"\x1b[0;38:5:200;48:2::10:20:30;58:5:9m\x1bP$qm\x1b\\");
        assert_eq!(
            *wrote.borrow(),
            vec![
                "\x1bP1$r0;4:3m\x1b\\",
                "\x1bP1$r0m\x1b\\",
                "\x1bP1$r0;1;3;4:5;7;31;102;58:2::1:2:3m\x1b\\",
                "\x1bP1$r0;38:5:200;48:2::10:20:30;58:5:9m\x1b\\",
            ]
        );
    }

    /// A setting the terminal does not report is answered as invalid, not
    /// left for the program to time out on.
    #[test]
    fn decrqss_answers_an_unreported_setting_as_invalid() {
        let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, PtyRecorder(wrote.clone()));

        drive(&mut term, b"\x1bP$q q\x1b\\\x1bP$qr\x1b\\");
        assert_eq!(*wrote.borrow(), vec!["\x1bP0$r\x1b\\", "\x1bP0$r\x1b\\"]);
    }

    /// `CSI ? 996 n` is answered from the scheme the embedder set, and not
    /// before it has set one (zestful addition).
    #[test]
    fn the_colour_scheme_query_is_answered_once_the_scheme_is_known() {
        let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, PtyRecorder(wrote.clone()));

        drive(&mut term, b"\x1b[?996n");
        assert!(wrote.borrow().is_empty(), "no scheme yet, so no guess");

        term.set_color_scheme(ColorScheme::Dark);
        drive(&mut term, b"\x1b[?996n");
        term.set_color_scheme(ColorScheme::Light);
        drive(&mut term, b"\x1b[?996n");
        assert_eq!(*wrote.borrow(), vec!["\x1b[?997;1n", "\x1b[?997;2n"]);
    }

    /// With `CSI ? 2031 h` on, a change of scheme is reported unasked, the
    /// same scheme again is not, and `CSI ? 2031 l` or a reset stops it.
    /// DECRQM reads the mode back (zestful addition).
    #[test]
    fn a_scheme_change_is_reported_only_while_mode_2031_is_on() {
        let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, PtyRecorder(wrote.clone()));
        term.set_color_scheme(ColorScheme::Dark);
        assert!(wrote.borrow().is_empty(), "the mode is off");

        drive(&mut term, b"\x1b[?2031$p");
        drive(&mut term, b"\x1b[?2031h");
        drive(&mut term, b"\x1b[?2031$p");
        term.set_color_scheme(ColorScheme::Light);
        term.set_color_scheme(ColorScheme::Light);
        drive(&mut term, b"\x1b[?2031l");
        term.set_color_scheme(ColorScheme::Dark);
        drive(&mut term, b"\x1b[?2031h");
        drive(&mut term, b"\x1bc");
        term.set_color_scheme(ColorScheme::Light);
        assert_eq!(*wrote.borrow(), vec!["\x1b[?2031;2$y", "\x1b[?2031;1$y", "\x1b[?997;2n",]);
    }

    /// Mode 1016 is remembered for the embedder, read back by DECRQM as set or
    /// reset (never "not recognised", which is what tells a program like herdr
    /// the terminal has it), and cleared by RIS (zestful addition).
    #[test]
    fn mode_1016_is_kept_reported_and_cleared() {
        let wrote = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, PtyRecorder(wrote.clone()));
        assert!(!term.sgr_pixel_mouse());
        drive(&mut term, b"\x1b[?1016$p");
        drive(&mut term, b"\x1b[?1006;1016h");
        assert!(term.sgr_pixel_mouse());
        assert!(term.mode().contains(TermMode::SGR_MOUSE), "1006 beside it is untouched");
        drive(&mut term, b"\x1b[?1016$p");
        drive(&mut term, b"\x1b[?1016l");
        assert!(!term.sgr_pixel_mouse());
        assert!(term.mode().contains(TermMode::SGR_MOUSE), "and stays when 1016 goes");
        drive(&mut term, b"\x1b[?1016h");
        drive(&mut term, b"\x1bc");
        assert!(!term.sgr_pixel_mouse(), "RIS clears it");
        assert_eq!(*wrote.borrow(), vec!["\x1b[?1016;2$y", "\x1b[?1016;1$y"]);
    }

    /// CSI 16 t is answered with the cell, CSI 14 t with the text area, and the
    /// two reports differ in their leading parameter (zestful addition).
    #[test]
    fn cell_size_pixels_is_reported_beside_the_text_area() {
        let answers = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, SizeRecorder(answers.clone()));

        term.cell_size_pixels();
        term.text_area_size_pixels();

        assert_eq!(
            *answers.borrow(),
            vec!["\x1b[6;16;8t".to_string(), "\x1b[4;48;80t".to_string()]
        );
    }

    #[test]
    fn scroll_display_page_up() {
        let size = TermSize::new(5, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 11 lines of scrollback.
        for _ in 0..20 {
            term.newline();
        }

        // Scrollable amount to top is 11.
        term.scroll_display(Scroll::PageUp);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(-1), Column(0)));
        assert_eq!(term.grid.display_offset(), 10);

        // Scrollable amount to top is 1.
        term.scroll_display(Scroll::PageUp);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(-2), Column(0)));
        assert_eq!(term.grid.display_offset(), 11);

        // Scrollable amount to top is 0.
        term.scroll_display(Scroll::PageUp);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(-2), Column(0)));
        assert_eq!(term.grid.display_offset(), 11);
    }

    #[test]
    fn scroll_display_page_down() {
        let size = TermSize::new(5, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 11 lines of scrollback.
        for _ in 0..20 {
            term.newline();
        }

        // Change display_offset to topmost.
        term.grid_mut().scroll_display(Scroll::Top);
        term.vi_mode_cursor = ViModeCursor::new(Point::new(Line(-11), Column(0)));

        // Scrollable amount to bottom is 11.
        term.scroll_display(Scroll::PageDown);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(-1), Column(0)));
        assert_eq!(term.grid.display_offset(), 1);

        // Scrollable amount to bottom is 1.
        term.scroll_display(Scroll::PageDown);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(0), Column(0)));
        assert_eq!(term.grid.display_offset(), 0);

        // Scrollable amount to bottom is 0.
        term.scroll_display(Scroll::PageDown);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(0), Column(0)));
        assert_eq!(term.grid.display_offset(), 0);
    }

    #[test]
    fn simple_selection_works() {
        let size = TermSize::new(5, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let grid = term.grid_mut();
        for i in 0..4 {
            if i == 1 {
                continue;
            }

            grid[Line(i)][Column(0)].c = '"';

            for j in 1..4 {
                grid[Line(i)][Column(j)].c = 'a';
            }

            grid[Line(i)][Column(4)].c = '"';
        }
        grid[Line(2)][Column(0)].c = ' ';
        grid[Line(2)][Column(4)].c = ' ';
        grid[Line(2)][Column(4)].flags.insert(Flags::WRAPLINE);
        grid[Line(3)][Column(0)].c = ' ';

        // Multiple lines contain an empty line.
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point { line: Line(0), column: Column(0) },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(2), column: Column(4) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\"aaa\"\n\n aaa ")));

        // A wrapline.
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point { line: Line(2), column: Column(0) },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(4) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from(" aaa  aaa\"")));
    }

    #[test]
    fn semantic_selection_works() {
        let size = TermSize::new(5, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut grid: Grid<Cell> = Grid::new(3, 5, 0);
        for i in 0..5 {
            for j in 0..2 {
                grid[Line(j)][Column(i)].c = 'a';
            }
        }
        grid[Line(0)][Column(0)].c = '"';
        grid[Line(0)][Column(3)].c = '"';
        grid[Line(1)][Column(2)].c = '"';
        grid[Line(0)][Column(4)].flags.insert(Flags::WRAPLINE);

        let mut escape_chars = String::from("\"");

        mem::swap(&mut term.grid, &mut grid);
        mem::swap(&mut term.config.semantic_escape_chars, &mut escape_chars);

        {
            term.selection = Some(Selection::new(
                SelectionType::Semantic,
                Point { line: Line(0), column: Column(1) },
                Side::Left,
            ));
            assert_eq!(term.selection_to_string(), Some(String::from("aa")));
        }

        {
            term.selection = Some(Selection::new(
                SelectionType::Semantic,
                Point { line: Line(0), column: Column(4) },
                Side::Left,
            ));
            assert_eq!(term.selection_to_string(), Some(String::from("aaa")));
        }

        {
            term.selection = Some(Selection::new(
                SelectionType::Semantic,
                Point { line: Line(1), column: Column(1) },
                Side::Left,
            ));
            assert_eq!(term.selection_to_string(), Some(String::from("aaa")));
        }
    }

    #[test]
    fn line_selection_works() {
        let size = TermSize::new(5, 1);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut grid: Grid<Cell> = Grid::new(1, 5, 0);
        for i in 0..5 {
            grid[Line(0)][Column(i)].c = 'a';
        }
        grid[Line(0)][Column(0)].c = '"';
        grid[Line(0)][Column(3)].c = '"';

        mem::swap(&mut term.grid, &mut grid);

        term.selection = Some(Selection::new(
            SelectionType::Lines,
            Point { line: Line(0), column: Column(3) },
            Side::Left,
        ));
        assert_eq!(term.selection_to_string(), Some(String::from("\"aa\"a\n")));
    }

    #[test]
    fn block_selection_works() {
        let size = TermSize::new(5, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let grid = term.grid_mut();
        for i in 1..4 {
            grid[Line(i)][Column(0)].c = '"';

            for j in 1..4 {
                grid[Line(i)][Column(j)].c = 'a';
            }

            grid[Line(i)][Column(4)].c = '"';
        }
        grid[Line(2)][Column(2)].c = ' ';
        grid[Line(2)][Column(4)].flags.insert(Flags::WRAPLINE);
        grid[Line(3)][Column(4)].c = ' ';

        term.selection = Some(Selection::new(
            SelectionType::Block,
            Point { line: Line(0), column: Column(3) },
            Side::Left,
        ));

        // The same column.
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(3) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\na\na\na")));

        // The first column.
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(0) }, Side::Left);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\n\"aa\n\"a\n\"aa")));

        // The last column.
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(4) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\na\"\na\"\na")));
    }

    /// Check that the grid can be serialized back and forth losslessly.
    ///
    /// This test is in the term module as opposed to the grid since we want to
    /// test this property with a T=Cell.
    #[test]
    #[cfg(feature = "serde")]
    fn grid_serde() {
        let grid: Grid<Cell> = Grid::new(24, 80, 0);
        let serialized = serde_json::to_string(&grid).expect("ser");
        let deserialized = serde_json::from_str::<Grid<Cell>>(&serialized).expect("de");

        assert_eq!(deserialized, grid);
    }

    #[test]
    fn input_line_drawing_character() {
        let size = TermSize::new(7, 17);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let cursor = Point::new(Line(0), Column(0));
        term.configure_charset(CharsetIndex::G0, StandardCharset::SpecialCharacterAndLineDrawing);
        term.input('a');

        assert_eq!(term.grid()[cursor].c, '▒');
    }

    #[test]
    fn clearing_viewport_keeps_history_position() {
        let size = TermSize::new(10, 20);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..29 {
            term.newline();
        }

        // Change the display area.
        term.scroll_display(Scroll::Top);

        assert_eq!(term.grid.display_offset(), 10);

        // Clear the viewport.
        term.clear_screen(ansi::ClearMode::All);

        assert_eq!(term.grid.display_offset(), 10);
    }

    #[test]
    fn clearing_viewport_with_vi_mode_keeps_history_position() {
        let size = TermSize::new(10, 20);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..29 {
            term.newline();
        }

        // Enable vi mode.
        term.toggle_vi_mode();

        // Change the display area and the vi cursor position.
        term.scroll_display(Scroll::Top);
        term.vi_mode_cursor.point = Point::new(Line(-5), Column(3));

        assert_eq!(term.grid.display_offset(), 10);

        // Clear the viewport.
        term.clear_screen(ansi::ClearMode::All);

        assert_eq!(term.grid.display_offset(), 10);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(-5), Column(3)));
    }

    #[test]
    fn clearing_scrollback_resets_display_offset() {
        let size = TermSize::new(10, 20);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..29 {
            term.newline();
        }

        // Change the display area.
        term.scroll_display(Scroll::Top);

        assert_eq!(term.grid.display_offset(), 10);

        // Clear the scrollback buffer.
        term.clear_screen(ansi::ClearMode::Saved);

        assert_eq!(term.grid.display_offset(), 0);
    }

    #[test]
    fn clearing_scrollback_sets_vi_cursor_into_viewport() {
        let size = TermSize::new(10, 20);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..29 {
            term.newline();
        }

        // Enable vi mode.
        term.toggle_vi_mode();

        // Change the display area and the vi cursor position.
        term.scroll_display(Scroll::Top);
        term.vi_mode_cursor.point = Point::new(Line(-5), Column(3));

        assert_eq!(term.grid.display_offset(), 10);

        // Clear the scrollback buffer.
        term.clear_screen(ansi::ClearMode::Saved);

        assert_eq!(term.grid.display_offset(), 0);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(0), Column(3)));
    }

    #[test]
    fn clear_saved_lines() {
        let size = TermSize::new(7, 17);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Add one line of scrollback.
        term.grid.scroll_up(&(Line(0)..Line(1)), 1);

        // Clear the history.
        term.clear_screen(ansi::ClearMode::Saved);

        // Make sure that scrolling does not change the grid.
        let mut scrolled_grid = term.grid.clone();
        scrolled_grid.scroll_display(Scroll::Top);

        // Truncate grids for comparison.
        scrolled_grid.truncate();
        term.grid.truncate();

        assert_eq!(term.grid, scrolled_grid);
    }

    #[test]
    fn vi_cursor_keep_pos_on_scrollback_buffer() {
        let size = TermSize::new(5, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 11 lines of scrollback.
        for _ in 0..20 {
            term.newline();
        }

        // Enable vi mode.
        term.toggle_vi_mode();

        term.scroll_display(Scroll::Top);
        term.vi_mode_cursor.point.line = Line(-11);

        term.linefeed();
        assert_eq!(term.vi_mode_cursor.point.line, Line(-12));
    }

    #[test]
    fn grow_lines_updates_active_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Increase visible lines.
        size.screen_lines = 30;
        term.resize(size);

        assert_eq!(term.history_size(), 0);
        assert_eq!(term.grid.cursor.point, Point::new(Line(19), Column(0)));
    }

    #[test]
    fn grow_lines_updates_inactive_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Enter alt screen.
        term.set_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        // Increase visible lines.
        size.screen_lines = 30;
        term.resize(size);

        // Leave alt screen.
        term.unset_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        assert_eq!(term.history_size(), 0);
        assert_eq!(term.grid.cursor.point, Point::new(Line(19), Column(0)));
    }

    #[test]
    fn shrink_lines_updates_active_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Increase visible lines.
        size.screen_lines = 5;
        term.resize(size);

        assert_eq!(term.history_size(), 15);
        assert_eq!(term.grid.cursor.point, Point::new(Line(4), Column(0)));
    }

    #[test]
    fn shrink_lines_updates_inactive_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Enter alt screen.
        term.set_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        // Increase visible lines.
        size.screen_lines = 5;
        term.resize(size);

        // Leave alt screen.
        term.unset_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        assert_eq!(term.history_size(), 15);
        assert_eq!(term.grid.cursor.point, Point::new(Line(4), Column(0)));
    }

    #[test]
    fn damage_public_usage() {
        let size = TermSize::new(10, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        // Reset terminal for partial damage tests since it's initialized as fully damaged.
        term.reset_damage();

        // Test that we damage input form [`Term::input`].

        let left = term.grid.cursor.point.column.0;
        term.input('d');
        term.input('a');
        term.input('m');
        term.input('a');
        term.input('g');
        term.input('e');
        let right = term.grid.cursor.point.column.0;

        let mut damaged_lines = match term.damage() {
            TermDamage::Full => panic!("Expected partial damage, however got Full"),
            TermDamage::Partial(damaged_lines) => damaged_lines,
        };
        assert_eq!(damaged_lines.next(), Some(LineDamageBounds { line: 0, left, right }));
        assert_eq!(damaged_lines.next(), None);
        term.reset_damage();

        // Create scrollback.
        for _ in 0..20 {
            term.newline();
        }

        match term.damage() {
            TermDamage::Full => (),
            TermDamage::Partial(_) => panic!("Expected Full damage, however got Partial "),
        };
        term.reset_damage();

        term.scroll_display(Scroll::Delta(10));
        term.reset_damage();

        // No damage when scrolled into viewport.
        for idx in 0..term.columns() {
            term.goto(idx as i32, idx);
        }
        let mut damaged_lines = match term.damage() {
            TermDamage::Full => panic!("Expected partial damage, however got Full"),
            TermDamage::Partial(damaged_lines) => damaged_lines,
        };
        assert_eq!(damaged_lines.next(), None);

        // Scroll back into the viewport, so we have 2 visible lines which terminal can write
        // to.
        term.scroll_display(Scroll::Delta(-2));
        term.reset_damage();

        term.goto(0, 0);
        term.goto(1, 0);
        term.goto(2, 0);
        let display_offset = term.grid().display_offset();
        let mut damaged_lines = match term.damage() {
            TermDamage::Full => panic!("Expected partial damage, however got Full"),
            TermDamage::Partial(damaged_lines) => damaged_lines,
        };
        assert_eq!(
            damaged_lines.next(),
            Some(LineDamageBounds { line: display_offset, left: 0, right: 0 })
        );
        assert_eq!(
            damaged_lines.next(),
            Some(LineDamageBounds { line: display_offset + 1, left: 0, right: 0 })
        );
        assert_eq!(damaged_lines.next(), None);
    }

    #[test]
    fn damage_cursor_movements() {
        let size = TermSize::new(10, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let num_cols = term.columns();
        // Reset terminal for partial damage tests since it's initialized as fully damaged.
        term.reset_damage();

        term.goto(1, 1);

        // NOTE While we can use `[Term::damage]` to access terminal damage information, in the
        // following tests we will be accessing `term.damage.lines` directly to avoid adding extra
        // damage information (like cursor and Vi cursor), which we're not testing.

        assert_eq!(term.damage.lines[0], LineDamageBounds { line: 0, left: 0, right: 0 });
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 1, right: 1 });
        term.damage.reset(num_cols);

        term.move_forward(3);
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 1, right: 4 });
        term.damage.reset(num_cols);

        term.move_backward(8);
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 0, right: 4 });
        term.goto(5, 5);
        term.damage.reset(num_cols);

        term.backspace();
        term.backspace();
        assert_eq!(term.damage.lines[5], LineDamageBounds { line: 5, left: 3, right: 5 });
        term.damage.reset(num_cols);

        term.move_up(1);
        assert_eq!(term.damage.lines[5], LineDamageBounds { line: 5, left: 3, right: 3 });
        assert_eq!(term.damage.lines[4], LineDamageBounds { line: 4, left: 3, right: 3 });
        term.damage.reset(num_cols);

        term.move_down(1);
        term.move_down(1);
        assert_eq!(term.damage.lines[4], LineDamageBounds { line: 4, left: 3, right: 3 });
        assert_eq!(term.damage.lines[5], LineDamageBounds { line: 5, left: 3, right: 3 });
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 3, right: 3 });
        term.damage.reset(num_cols);

        term.wrapline();
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 3, right: 3 });
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 0 });
        term.move_forward(3);
        term.move_up(1);
        term.damage.reset(num_cols);

        term.linefeed();
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 3, right: 3 });
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 3, right: 3 });
        term.damage.reset(num_cols);

        term.carriage_return();
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 3 });
        term.damage.reset(num_cols);

        term.erase_chars(5);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 5 });
        term.damage.reset(num_cols);

        term.delete_chars(3);
        let right = term.columns() - 1;
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right });
        term.move_forward(term.columns());
        term.damage.reset(num_cols);

        term.move_backward_tabs(1);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right });
        term.save_cursor_position();
        term.goto(1, 1);
        term.damage.reset(num_cols);

        term.restore_cursor_position();
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 1, right: 1 });
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right: 8 });
        term.damage.reset(num_cols);

        term.clear_line(ansi::LineClearMode::All);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right });
        term.damage.reset(num_cols);

        term.clear_line(ansi::LineClearMode::Left);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 8 });
        term.damage.reset(num_cols);

        term.clear_line(ansi::LineClearMode::Right);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right });
        term.damage.reset(num_cols);

        term.reverse_index();
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right: 8 });
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 8, right: 8 });
    }

    #[test]
    fn full_damage() {
        let size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        assert!(term.damage.full);
        for _ in 0..20 {
            term.newline();
        }
        term.reset_damage();

        term.clear_screen(ansi::ClearMode::Above);
        assert!(term.damage.full);
        term.reset_damage();

        term.scroll_display(Scroll::Top);
        assert!(term.damage.full);
        term.reset_damage();

        // Sequential call to scroll display without doing anything shouldn't damage.
        term.scroll_display(Scroll::Top);
        assert!(!term.damage.full);
        term.reset_damage();

        term.set_options(Config::default());
        assert!(term.damage.full);
        term.reset_damage();

        term.scroll_down_relative(Line(5), 2);
        assert!(term.damage.full);
        term.reset_damage();

        term.scroll_up_relative(Line(3), 2);
        assert!(term.damage.full);
        term.reset_damage();

        term.deccolm();
        assert!(term.damage.full);
        term.reset_damage();

        term.decaln();
        assert!(term.damage.full);
        term.reset_damage();

        term.set_mode(NamedMode::Insert.into());
        // Just setting `Insert` mode shouldn't mark terminal as damaged.
        assert!(!term.damage.full);
        term.reset_damage();

        let color_index = 257;
        term.set_color(color_index, Rgb::default());
        assert!(term.damage.full);
        term.reset_damage();

        // Setting the same color once again shouldn't trigger full damage.
        term.set_color(color_index, Rgb::default());
        assert!(!term.damage.full);

        term.reset_color(color_index);
        assert!(term.damage.full);
        term.reset_damage();

        // We shouldn't trigger fully damage when cursor gets update.
        term.set_color(NamedColor::Cursor as usize, Rgb::default());
        assert!(!term.damage.full);

        // However requesting terminal damage should mark terminal as fully damaged in `Insert`
        // mode.
        let _ = term.damage();
        assert!(term.damage.full);
        term.reset_damage();

        term.unset_mode(NamedMode::Insert.into());
        assert!(term.damage.full);
        term.reset_damage();

        // Keep this as a last check, so we don't have to deal with restoring from alt-screen.
        term.swap_alt();
        assert!(term.damage.full);
        term.reset_damage();

        let size = TermSize::new(10, 10);
        term.resize(size);
        assert!(term.damage.full);
    }

    #[test]
    fn window_title() {
        let size = TermSize::new(7, 17);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Title None by default.
        assert_eq!(term.title, None);

        // Title can be set.
        term.set_title(Some("Test".into()));
        assert_eq!(term.title, Some("Test".into()));

        // Title can be pushed onto stack.
        term.push_title();
        term.set_title(Some("Next".into()));
        assert_eq!(term.title, Some("Next".into()));
        assert_eq!(term.title_stack.first().unwrap(), &Some("Test".into()));

        // Title can be popped from stack and set as the window title.
        term.pop_title();
        assert_eq!(term.title, Some("Test".into()));
        assert!(term.title_stack.is_empty());

        // Title stack doesn't grow infinitely.
        for _ in 0..4097 {
            term.push_title();
        }
        assert_eq!(term.title_stack.len(), 4096);

        // Title and title stack reset when terminal state is reset.
        term.push_title();
        term.reset_state();
        assert_eq!(term.title, None);
        assert!(term.title_stack.is_empty());

        // Title stack pops back to default.
        term.title = None;
        term.push_title();
        term.set_title(Some("Test".into()));
        term.pop_title();
        assert_eq!(term.title, None);

        // Title can be reset to default.
        term.title = Some("Test".into());
        term.set_title(None);
        assert_eq!(term.title, None);
    }

    #[test]
    fn parse_cargo_version() {
        assert!(version_number(env!("CARGO_PKG_VERSION")) >= 10_01);
        assert_eq!(version_number("0.0.1-dev"), 1);
        assert_eq!(version_number("0.1.2-dev"), 1_02);
        assert_eq!(version_number("1.2.3-dev"), 1_02_03);
        assert_eq!(version_number("999.99.99"), 9_99_99_99);
    }

    /// Pull just the APC payloads out of a drained event stream.
    fn apc_only(events: &[GraphicsEvent]) -> Vec<Vec<u8>> {
        events
            .iter()
            .filter_map(|e| match e {
                GraphicsEvent::Apc { payload, .. } => Some(payload.clone()),
                _ => None,
            })
            .collect()
    }

    fn apc_anchors(events: &[GraphicsEvent]) -> Vec<DispatchAnchor> {
        events
            .iter()
            .filter_map(|e| match e {
                GraphicsEvent::Apc { anchor, .. } => Some(*anchor),
                _ => None,
            })
            .collect()
    }

    /// **zestful.** A kitty graphics command must survive the whole path:
    /// `Processor::advance` -> the forked vte parser -> `Handler::apc_dispatch`
    /// -> `Term`'s queue. This is the seam the graphics engine drains.
    #[test]
    fn apc_payload_reaches_term_through_the_parser() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        assert!(!term.has_graphics_events());
        parser.advance(&mut term, b"\x1b_Gf=100,a=T,i=1;iVBORw0KGgo=\x1b\\");

        assert!(term.has_graphics_events());
        let drained = term.take_graphics_events();
        assert_eq!(apc_only(&drained), vec![b"Gf=100,a=T,i=1;iVBORw0KGgo=".to_vec()]);
        assert!(!term.has_graphics_events(), "draining must empty the queue");
    }

    /// Pull the OSC numbers out of a drained unhandled-OSC queue.
    fn osc_numbers(oscs: &[UnhandledOsc]) -> Vec<Vec<u8>> {
        oscs.iter().map(|o| o.params[0].clone()).collect()
    }

    /// **zestful.** An OSC `vte` does not implement must survive the whole
    /// path: `Processor::advance` -> the forked vte parser -> `osc_dispatch`'s
    /// passthrough -> `Handler::osc_unhandled` -> `Term`'s queue.
    ///
    /// This is `apc_payload_reaches_term_through_the_parser`'s twin, and it
    /// exists for the reason that one does: the fork's own test suite pins the
    /// parser handing a payload to a LOCAL test `Handler`, which says nothing
    /// about `Term` — the only implementor that ships. Before this, an OSC 133
    /// reached vte, was forwarded, and died in `Handler::osc_unhandled`'s
    /// defaulted empty body, and no test in either repository could see it.
    ///
    /// The empty assertion first is a calibration and it is sound by
    /// CONSTRUCTION rather than by observation: this `Term` was made two lines
    /// above and nothing has been advanced into it, so there is no thread and
    /// no earlier write that could have filled the queue.
    #[test]
    fn an_unhandled_osc_reaches_term_through_the_parser() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        assert!(!term.has_unhandled_oscs());
        parser.advance(&mut term, b"\x1b]133;A\x07");

        assert!(term.has_unhandled_oscs());
        let drained = term.take_unhandled_oscs();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].params[0], b"133".to_vec());
        assert_eq!(drained[0].params[1], b"A".to_vec(), "the sub-parameter survives");
        assert!(!term.has_unhandled_oscs(), "draining must empty the queue");
    }

    /// **zestful.** The anchor names the row the OSC ARRIVED on, not the row
    /// the drain happens to find.
    ///
    /// This is the whole reason [`UnhandledOsc`] carries a
    /// [`DispatchAnchor`], and it is written as a DIFFERENCE rather than as a
    /// value so it cannot pass by coincidence: the mark and the drain are
    /// asserted to disagree, and the anchor is asserted to be the mark.
    ///
    /// Calibrated by construction. The grid is 5 rows and seven lines are
    /// written after the mark, so the drain-time cursor is provably not where
    /// the mark was — the second assertion below fails if that setup ever stops
    /// being true, which would make the third vacuous rather than wrong.
    /// Recording an anchor at drain time gives `7` here where the truth is `0`.
    ///
    /// # THE SEVEN LINES ARE THE TEST. DO NOT TRIM THEM AS SETUP.
    ///
    /// This defect's error is the VOLUME OF OUTPUT THAT FOLLOWED THE MARK, so
    /// on the obvious fixture — a mark on a fresh grid with nothing after it —
    /// the right and wrong answers are both `0` and the test passes with the
    /// bug fully present. That is why it survived: not because anyone aimed a
    /// test wrong, but because **the natural input makes the two answers
    /// coincide**. You write `echo hi`; you do not write "seven lines, then
    /// read the mark".
    ///
    /// So the fixture is chosen to separate them, and shortening it here would
    /// restore the blind spot with nothing going red. When testing a POSITIONAL
    /// or ACCUMULATING quantity, ask what makes the right and wrong answers
    /// DIFFER, and put that in the fixture.
    #[test]
    fn the_osc_anchor_is_where_the_mark_arrived_not_where_the_drain_finds_the_cursor() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b]133;A\x07");
        let at_mark = term.grid.scrolled_off() as i64 + i64::from(term.grid.cursor.point.line.0);

        parser.advance(&mut term, b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\n");
        let at_drain = term.grid.scrolled_off() as i64 + i64::from(term.grid.cursor.point.line.0);

        let drained = term.take_unhandled_oscs();
        assert_eq!(drained.len(), 1, "the mark is queued");

        assert_eq!(at_mark, 0, "the mark landed on the first row of a fresh grid");
        assert_ne!(
            at_mark, at_drain,
            "THE CALIBRATION: the output must have moved the cursor, or the \
             assertion below cannot tell an anchor from a drain-time read"
        );
        assert_eq!(
            drained[0].anchor.absolute_line, at_mark,
            "the anchor is the row the mark arrived on ({at_mark}), not the row \
             the drain found ({at_drain})"
        );
    }

    /// An OSC `vte` DOES implement must not also arrive here.
    ///
    /// **The control for the test above**, and it is not decoration: a
    /// passthrough that forwarded everything would satisfy that test and would
    /// duplicate every title, colour query and clipboard write into a queue the
    /// embedder then has to filter. vte pins this at its own layer; what this
    /// adds is that the two paths stay separate at `Term`, which is where both
    /// arrive.
    ///
    /// # What can and cannot make this fail, said plainly
    ///
    /// **No change in this crate can.** Deleting `osc_unhandled` below leaves
    /// this green, correctly — it asserts an absence, and the absence is more
    /// true with no override than with one. It is calibrated by the OTHER
    /// direction: what fails it is a `vte` repin that widened the passthrough
    /// to forward OSCs vte implements. That is the regression it exists for,
    /// and it is a real one — the pin moves and this crate does not.
    ///
    /// So do not read its green as evidence about the queue. The three tests
    /// around it are what carry that, and all three go red when the override is
    /// removed.
    #[test]
    fn a_handled_osc_does_not_also_reach_the_queue() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b]0;a title\x07");

        assert_eq!(term.title, Some("a title".to_owned()), "calibrate: OSC 0 was handled");
        assert!(!term.has_unhandled_oscs(), "OSC 0 is handled by vte");
        assert!(term.take_osc_output().is_empty(), "title recording needs an opt-in");
    }

    #[test]
    fn opted_in_titles_and_unhandled_oscs_share_parser_order() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        term.queue_osc_titles();
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(
            &mut term,
            b"\x1b]0;Waiting\x07\x1b]9;old\x07\x1b]2;Working\x1b\\\x1b]9;new\x07",
        );

        let events = term.take_osc_output();
        let [OscOutput::TitleChanged(Some(waiting)), OscOutput::Unhandled(old),
            OscOutput::TitleChanged(Some(working)), OscOutput::Unhandled(new)] = events.as_slice()
        else {
            panic!("wrong dispatch order: {events:?}");
        };
        assert_eq!(waiting, "Waiting");
        assert_eq!(old.params, [b"9".to_vec(), b"old".to_vec()]);
        assert_eq!(working, "Working");
        assert_eq!(new.params, [b"9".to_vec(), b"new".to_vec()]);
        assert!(term.take_osc_output().is_empty());
    }

    #[test]
    fn osc_output_overflow_discards_only_the_oldest_titles() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        term.queue_osc_titles();
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b]9;oldest\x07");
        let title_writes = 2 * MAX_QUEUED_OSC_TITLES;
        for i in 0..title_writes {
            parser.advance(&mut term, format!("\x1b]2;{i}\x07").as_bytes());
        }
        parser.advance(&mut term, b"\x1b]9;recent\x07\x1bc");
        assert!(term.osc_output_lost_title());
        assert_eq!(term.title(), None);

        let events = term.take_osc_output();
        assert!(!term.osc_output_lost_title());
        let [OscOutput::Unhandled(oldest), titles @ .., OscOutput::Unhandled(recent),
            OscOutput::TitleChanged(None)] = events.as_slice()
        else {
            panic!("wrong dispatch order: {events:?}");
        };
        assert_eq!(oldest.params[1].as_slice(), b"oldest");
        assert_eq!(recent.params[1].as_slice(), b"recent");
        assert_eq!(titles.len() + 1, MAX_QUEUED_OSC_TITLES);
        let first_title = title_writes - titles.len();
        for (i, title) in (first_title..).zip(titles) {
            assert_eq!(title, &OscOutput::TitleChanged(Some(i.to_string())));
        }

        parser.advance(&mut term, b"\x1b]2;Next drain\x07");
        assert!(!term.osc_output_lost_title());
        assert_eq!(
            term.take_osc_output(),
            [OscOutput::TitleChanged(Some("Next drain".into()))]
        );
    }

    #[test]
    fn opted_in_drain_keeps_the_wait_notification_before_200_unhandled_oscs() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        term.queue_osc_titles();
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b]9;Waiting for input\x07");
        for i in 0..200 {
            parser.advance(&mut term, format!("\x1b]9;4;1;{i}\x07").as_bytes());
        }

        assert!(!term.osc_output_lost_title());
        let events = term.take_osc_output();
        assert_eq!(events.len(), 201);
        let [OscOutput::Unhandled(wait), progress @ ..] = events.as_slice() else {
            panic!("missing wait notification: {events:?}");
        };
        assert_eq!(wait.params[1].as_slice(), b"Waiting for input");
        for (i, event) in progress.iter().enumerate() {
            let OscOutput::Unhandled(osc) = event else {
                panic!("expected an unhandled OSC, got {event:?}");
            };
            assert_eq!(osc.params[3].as_slice(), i.to_string().as_bytes());
        }
    }

    #[test]
    fn default_osc_drain_keeps_more_than_the_title_capture_limit() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        for i in 0..=MAX_QUEUED_OSC_TITLES {
            parser.advance(&mut term, format!("\x1b]9;{i}\x07").as_bytes());
        }

        let events = term.take_unhandled_oscs();
        assert_eq!(events.len(), MAX_QUEUED_OSC_TITLES + 1);
        for (i, event) in events.iter().enumerate() {
            assert_eq!(event.params[1].as_slice(), i.to_string().as_bytes());
        }
    }

    /// Several unhandled OSCs arrive in stream order, and text between them is
    /// unaffected.
    ///
    /// Order is the property the embedder cannot recover for itself. It matters
    /// most for the one this seam retires: OSC 133's marks are `A`, `B`, `C`,
    /// `D` per prompt and mean nothing shuffled.
    #[test]
    fn unhandled_oscs_queue_in_stream_order_around_text() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b]133;A\x07AB\x1b]9;4;1;42\x07CD\x1b]777;notify;t;b\x07");

        let drained = term.take_unhandled_oscs();
        assert_eq!(
            osc_numbers(&drained),
            vec![b"133".to_vec(), b"9".to_vec(), b"777".to_vec()],
            "three unhandled OSCs, in the order they arrived"
        );
        // The 9;4 progress report keeps every field, which is what makes a
        // match arm upstack possible at all.
        assert_eq!(
            drained[1].params,
            vec![b"9".to_vec(), b"4".to_vec(), b"1".to_vec(), b"42".to_vec()]
        );

        let row: String = (0..4).map(|c| term.grid[Line(0)][Column(c)].c).collect();
        assert_eq!(row, "ABCD", "the OSCs are consumed by the parser, not printed");
    }

    /// A `ESC \` (ST) terminator reaches the queue exactly as `BEL` does.
    ///
    /// Both spellings are legal and shells differ. `osc133.rs`, the hand-rolled
    /// scanner this seam exists to retire, needed eight states to get this
    /// right; here it is the parser's problem and already solved.
    #[test]
    fn an_st_terminated_unhandled_osc_arrives_too() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b]133;D;0\x1b\\");

        let drained = term.take_unhandled_oscs();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].params, vec![b"133".to_vec(), b"D".to_vec(), b"0".to_vec()]);
    }

    #[test]
    fn a_row_keeps_its_number_when_narrowing_adds_history_and_the_screen_grows() {
        let mut term = Term::new(Config::default(), &TermSize::new(20, 4), VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"aaaaaaaaaaaaaaaaaaaa\r\nbbbbbbbbbbbbbbbbbbbb\r\n");
        term.resize(TermSize::new(6, 4));
        parser.advance(&mut term, b"X");
        let row_of_x = |term: &Term<VoidListener>| {
            (0..term.screen_lines() as i32)
                .find(|&line| term.grid()[Line(line)][Column(0)].c == 'X')
                .expect("X is on screen")
        };
        let number = term.grid().scrolled_off() as i64 + i64::from(row_of_x(&term));

        term.resize(TermSize::new(6, 12));

        assert_eq!(term.grid().scrolled_off() as i64 + i64::from(row_of_x(&term)), number);
    }

    #[test]
    fn apc_hook_runs_before_the_next_byte_is_read() {
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        term.set_apc_hook(|term| {
            assert_eq!(term.take_graphics_events().len(), 1);
            term.move_forward(3);
        });
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"a\x1b_Gx\x1b\\b\x1b_Gy\x1b\\c");

        let row: String = (0..10).map(|column| term.grid()[Line(0)][Column(column)].c).collect();
        assert_eq!(row, "a   b   c ");
    }

    #[test]
    fn apc_hook_runs_after_each_switch_reset_and_full_erase() {
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = std::sync::Arc::clone(&seen);
        term.set_apc_hook(move |term| {
            let alt = term.mode().contains(TermMode::ALT_SCREEN);
            let first = term.grid()[Line(0)][Column(0)].c;
            record.lock().unwrap().push((alt, first, term.take_graphics_events().len()));
        });
        let mut parser: ansi::Processor = ansi::Processor::new();
        let mut run = |term: &mut Term<VoidListener>, bytes: &[u8]| {
            parser.advance(term, bytes);
            std::mem::take(&mut *seen.lock().unwrap())
        };

        // Each call comes once, with the change already made.
        assert_eq!(run(&mut term, b"m\x1b[?1049h"), [(true, ' ', 0)]);
        assert_eq!(run(&mut term, b"\x1b[Ha\x1b[?1049l"), [(false, 'm', 0)]);
        assert_eq!(run(&mut term, b"\x1b[2J"), [(false, ' ', 1)]);
        assert_eq!(run(&mut term, b"\x1b[?1049h\x1b[Ha"), [(true, ' ', 0)]);
        assert_eq!(run(&mut term, b"\x1bc"), [(false, ' ', 1)]);

        // Nothing changes on these: a switch to the screen already shown, the
        // erases that leave pictures alone, and a resize.
        assert_eq!(run(&mut term, b"\x1b[?1049l\x1b[J\x1b[1J\x1b[3J"), []);
        term.resize(TermSize::new(8, 2));
        assert_eq!(run(&mut term, b""), []);
    }

    /// Text around a graphics command must still land on the grid: the APC is
    /// consumed by the parser, not printed, and does not disturb the cursor.
    #[test]
    fn text_around_an_apc_is_unaffected() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"AB\x1b_Gi=1;DATA\x1b\\CD");

        assert_eq!(apc_only(&term.take_graphics_events())[0], b"Gi=1;DATA".to_vec());
        let row: String = (0..4).map(|c| term.grid[Line(0)][Column(c)].c).collect();
        assert_eq!(row, "ABCD");
    }

    /// Chunked transmission (`m=1`) arrives as several payloads in order — the
    /// assembler upstack needs them ordered and complete.
    #[test]
    fn chunked_apc_payloads_queue_in_order() {
        let size = TermSize::new(10, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b_Gi=1,m=1;AAAA\x1b\\");
        parser.advance(&mut term, b"\x1b_Gm=1;BBBB\x1b\\");
        parser.advance(&mut term, b"\x1b_Gm=0;CCCC\x1b\\");

        let payloads = apc_only(&term.take_graphics_events());
        assert_eq!(
            payloads,
            vec![b"Gi=1,m=1;AAAA".to_vec(), b"Gm=1;BBBB".to_vec(), b"Gm=0;CCCC".to_vec(),]
        );
    }

    /// The anchor is captured where the image arrived, NOT where the cursor
    /// ended up. Regression: the queue used to carry bytes only, so a shell
    /// prompt following `icat` in the same read moved the cursor six columns
    /// before the embedder could look, and the placement anchored there.
    #[test]
    fn anchor_is_captured_at_dispatch_not_at_drain() {
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"AB\x1b_Ga=T,i=1;DATA\x1b\\CDEFGH");

        let drained = apc_anchors(&term.take_graphics_events());
        assert_eq!(drained.len(), 1);
        assert_eq!(
            drained[0].point,
            Point::new(Line(0), Column(2)),
            "anchored where the image was"
        );
        assert_eq!(
            term.grid().cursor.point,
            Point::new(Line(0), Column(8)),
            "cursor has moved on since"
        );
    }

    /// Two images in one read anchor independently.
    #[test]
    fn each_image_in_one_read_gets_its_own_anchor() {
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"A\x1b_Gi=1;ONE\x1b\\BB\x1b_Gi=2;TWO\x1b\\CCC");

        let anchors = apc_anchors(&term.take_graphics_events());
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[0].point.column, Column(1));
        assert_eq!(anchors[1].point.column, Column(3));
    }

    /// Newlines after an image move it up a line; the captured line is the one
    /// it arrived on.
    #[test]
    fn anchor_survives_lines_added_after_it() {
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\r\n\r\n\x1b_Gi=1;IMG\x1b\\\r\nafter");

        let anchors = apc_anchors(&term.take_graphics_events());
        assert_eq!(anchors[0].point.line, Line(2), "arrived on the third line");
    }

    /// The absolute anchor survives scrolling that happens after the image
    /// arrived — which is the whole point, since a shell prompt following
    /// `icat` scrolls the grid in the same read.
    #[test]
    fn absolute_anchor_survives_scrolling_after_it() {
        let size = TermSize::new(20, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"one\r\ntwo\r\n\x1b_Gi=1;IMG\x1b\\three\r\nfour\r\nfive");

        let anchor = apc_anchors(&term.take_graphics_events())[0];

        // Where is the anchored row *now*?
        let now = anchor.absolute_line - term.grid().scrolled_off() as i64;
        assert_eq!(now, 0, "the row the image was on has scrolled up to line 0");

        // And it still holds the text that was on it when the image arrived.
        let row: String = (0..5).map(|c| term.grid()[Line(now as i32)][Column(c)].c).collect();
        assert_eq!(row.trim_end(), "three");
    }

    /// The reason the anchor is absolute rather than a `history_size` delta:
    /// `history_size` saturates once scrollback is full, and then a delta
    /// under-reports. `scrolled_off` does not.
    #[test]
    fn absolute_anchor_still_works_when_scrollback_is_saturated() {
        let size = TermSize::new(10, 2);
        let mut config = Config::default();
        config.scrolling_history = 2; // tiny, so it saturates immediately
        let mut term = Term::new(config, &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b_Gi=1;IMG\x1b\\");
        let anchor = apc_anchors(&term.take_graphics_events())[0];
        let history_then = term.grid().history_size();

        // Scroll far past what scrollback can hold.
        for _ in 0..20 {
            parser.advance(&mut term, b"x\r\n");
        }

        let history_delta = term.grid().history_size() - history_then;
        let true_scroll = term.grid().scrolled_off() as i64 - anchor.absolute_line;

        assert_eq!(history_delta, 2, "history_size saturated at the 2-line limit");
        assert!(
            true_scroll > history_delta as i64,
            "scrolled_off kept counting ({true_scroll}) where history_size stopped ({history_delta}) \
             -- this is exactly what a delta-based anchor would have got wrong",
        );
    }

    /// An anchor taken with nothing following it points at the live cursor row.
    #[test]
    fn absolute_anchor_matches_the_cursor_when_nothing_follows() {
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\r\n\x1b_Gi=1;IMG\x1b\\");
        let anchor = apc_anchors(&term.take_graphics_events())[0];
        let now = anchor.absolute_line - term.grid().scrolled_off() as i64;
        assert_eq!(now, i64::from(term.grid().cursor.point.line.0));
    }

    /// The anchor records the viewport offset too, so an image placed while
    /// scrolled back is not mislocated.
    #[test]
    fn anchor_records_the_display_offset() {
        let size = TermSize::new(20, 2);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"a\r\nb\r\nc\r\nd\r\n");
        term.scroll_display(Scroll::Delta(2));
        let offset = term.grid().display_offset();
        assert!(offset > 0, "precondition: viewport is scrolled back");

        parser.advance(&mut term, b"\x1b_Gi=1;IMG\x1b\\");
        assert_eq!(apc_anchors(&term.take_graphics_events())[0].display_offset, offset);
    }

    /// The scroll counter is deliberately **never** reset, including by RIS.
    /// Monotonicity is what makes a stale anchor resolve to an obviously
    /// invalid row rather than a plausible wrong one, so this is load-bearing
    /// rather than an oversight. Pinned so that "fixing" it fails here.
    #[test]
    fn scrolled_off_survives_ris() {
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"a\r\nb\r\nc\r\nd\r\n");
        let before = term.grid().scrolled_off();
        assert!(before > 0, "precondition: something scrolled");

        parser.advance(&mut term, b"\x1bc"); // RIS

        assert_eq!(term.grid().scrolled_off(), before, "RIS must not rewind the counter");
    }

    /// A row keeps its absolute position when the screen gets taller or
    /// shorter: the anchor still names the row the text is on. A picture is
    /// placed by its anchor, so a miscount here moves it off its text.
    #[test]
    fn an_anchor_still_names_its_row_after_a_height_change() {
        let find = |term: &Term<VoidListener>| -> i64 {
            let top = -(term.grid().history_size() as i32);
            (top..term.screen_lines() as i32)
                .find(|line| term.grid()[Line(*line)][Column(0)].c == '@')
                .expect("the marked row is still in the grid")
                .into()
        };

        // `before` rows come first, then the marked row, then `after` rows.
        for (before, after) in [(1, 0), (1, 3), (9, 0), (9, 1), (3, 9), (30, 2)] {
            for keeps_history in [false, true] {
                for heights in [&[24][..], &[7], &[3], &[7, 5], &[3, 24], &[24, 4, 9]] {
                    let config =
                        Config { grow_keeps_history: keeps_history, ..Config::default() };
                    let mut term = Term::new(config, &TermSize::new(20, 5), VoidListener);
                    let mut parser: ansi::Processor = ansi::Processor::new();
                    let text = format!(
                        "{}@\x1b_Gi=1;IMG\x1b\\{}",
                        "x\r\n".repeat(before),
                        "\r\ny".repeat(after)
                    );
                    parser.advance(&mut term, text.as_bytes());
                    let anchor = apc_anchors(&term.take_graphics_events())[0];

                    for height in heights {
                        term.resize(TermSize::new(20, *height));
                        assert_eq!(
                            anchor.absolute_line - term.grid().scrolled_off() as i64,
                            find(&term),
                            "{before} rows before, {after} after, resized through {heights:?} to \
                             {height}, grow_keeps_history {keeps_history}",
                        );
                    }
                }
            }
        }
    }

    /// The screen that is not in front is resized too, and its anchors hold.
    #[test]
    fn an_anchor_on_the_main_screen_holds_through_a_resize_on_the_other_one() {
        let mut term = Term::new(Config::default(), &TermSize::new(20, 5), VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"start\r\n@\x1b_Gi=1;IMG\x1b\\\x1b[?1049h");
        let anchor = apc_anchors(&term.take_graphics_events())[0];

        term.resize(TermSize::new(20, 24));
        parser.advance(&mut term, b"\x1b[?1049l");

        let now = anchor.absolute_line - term.grid().scrolled_off() as i64;
        assert_eq!(now, 1);
        assert_eq!(term.grid()[Line(1)][Column(0)].c, '@');
    }

    // ---- screen events -----------------------------------------------------

    /// The ERASE MODE must survive to the drain. The graphics protocol clears
    /// images on `ED 2` but not on `ED 0` or `ED 1`, so a consumer told only
    /// "the screen was erased" cannot implement that rule — and a test of the
    /// rule could not fail. This is the acceptance criterion for the whole
    /// queue, not a nicety.
    #[test]
    fn each_erase_mode_arrives_distinguishably() {
        let cases: [(&[u8], ansi::ClearMode); 4] = [
            (b"\x1b[0J", ansi::ClearMode::Below),
            (b"\x1b[1J", ansi::ClearMode::Above),
            (b"\x1b[2J", ansi::ClearMode::All),
            (b"\x1b[3J", ansi::ClearMode::Saved),
        ];
        for (input, expected) in cases {
            let size = TermSize::new(10, 3);
            let mut term = Term::new(Config::default(), &size, VoidListener);
            let mut parser: ansi::Processor = ansi::Processor::new();
            parser.advance(&mut term, input);

            let events = term.take_graphics_events();
            assert_eq!(
                events,
                vec![GraphicsEvent::ClearScreen { mode: expected }],
                "input {:?} must arrive as {:?}",
                String::from_utf8_lossy(input),
                expected,
            );
        }
    }

    /// The mirror: erases that are NOT `ED` must not masquerade as one. `EL`,
    /// `DCH` and `ECH` all clear cells and none of them clears graphics.
    #[test]
    fn line_and_character_erases_are_not_screen_clears() {
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"hello\x1b[K\x1b[2P\x1b[3X\x1b[1K");

        assert!(
            term.take_graphics_events().is_empty(),
            "EL, DCH and ECH must not produce a ClearScreen",
        );
    }

    /// **The reason this is one queue and not two.** An image, an erase and a
    /// second image can arrive in a single `read()`. Parallel queues drained
    /// together would say "two images, one clear" with no way to tell which
    /// image the clear applies to — which is the question the consumer exists
    /// to answer.
    #[test]
    fn images_and_erases_keep_their_order() {
        let size = TermSize::new(20, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b_Gi=1;FIRST\x1b\\\x1b[2J\x1b_Gi=2;SECOND\x1b\\");

        let events = term.take_graphics_events();
        assert_eq!(events.len(), 3);
        assert!(
            matches!(&events[0], GraphicsEvent::Apc { payload, .. } if payload == b"Gi=1;FIRST")
        );
        assert_eq!(events[1], GraphicsEvent::ClearScreen { mode: ansi::ClearMode::All });
        assert!(
            matches!(&events[2], GraphicsEvent::Apc { payload, .. } if payload == b"Gi=2;SECOND")
        );
    }

    #[test]
    fn ris_arrives_as_a_reset() {
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b_Gi=1;IMG\x1b\\\x1bc");

        let events = term.take_graphics_events();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], GraphicsEvent::Apc { .. }));
        assert_eq!(events[1], GraphicsEvent::Reset, "the image was placed before the reset");
    }

    #[test]
    fn a_resize_is_reported_with_its_new_size() {
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let _ = term.take_graphics_events();

        term.resize(TermSize::new(20, 5));

        assert_eq!(
            term.take_graphics_events(),
            vec![GraphicsEvent::Resize { columns: 20, screen_lines: 5 }],
        );
    }

    /// A resize to the same size is not a resize.
    #[test]
    fn a_no_op_resize_reports_nothing() {
        let size = TermSize::new(10, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let _ = term.take_graphics_events();

        term.resize(TermSize::new(10, 3));

        assert!(term.take_graphics_events().is_empty());
    }

    /// Ordinary output produces no events at all, so the queue cannot grow
    /// without bound on a terminal that never uses graphics.
    #[test]
    fn plain_text_produces_no_graphics_events() {
        let size = TermSize::new(20, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"hello world\r\nsecond line\r\n\x1b[1;32mcoloured\x1b[0m");

        assert!(term.take_graphics_events().is_empty());
    }
}
