mod hints;
mod mappings;

pub mod agent_theme;
mod alacritty;
pub mod color_scheme;
mod pty_info;
pub mod shell_integration;
pub mod terminal_settings;

#[cfg(not(windows))]
use anyhow::Context as _;
use anyhow::{Result, bail};
use futures_lite::future::yield_now;
use log::trace;

use futures::{
    FutureExt,
    channel::mpsc::{UnboundedReceiver, unbounded},
};

use itertools::Itertools as _;
use mappings::mouse::{
    alt_scroll, grid_point, grid_point_and_side, mouse_button_report, mouse_moved_report,
    scroll_report,
};

use async_channel::{Receiver, Sender};
use collections::{HashMap, VecDeque};
use futures::StreamExt;
use pty_info::{ProcessIdGetter, PtyProcessInfo};
use serde::{Deserialize, Serialize};
use settings::Settings;
use task::{HideStrategy, Shell, ShellKind, SpawnInTerminal};
use terminal_settings::{
    AlternateScroll, CursorShape as SettingsCursorShape, HintRule, SmartSelectionAction,
    TerminalSettings,
};
use theme::{ActiveTheme, Theme};
use urlencoding;
use util::{ResultExt as _, paths::PathStyle, truncate_and_trailoff};

pub use alacritty_terminal::term::cell::CellTextSizing;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::{
    borrow::Cow,
    cmp::{self, min},
    fmt::{self, Display, Formatter},
    ops::{BitOr, BitOrAssign, Deref, Range as StdRange},
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use thiserror::Error;
pub use vte::ansi::cursor_icon::CursorIcon;
use vte::ansi::{Attr, Handler, Processor, StdSyncHandler};
pub use vte::ansi::{Color, NamedColor, Rgb};

use gpui::{
    App, AppContext as _, BackgroundExecutor, Bounds, ClipboardItem, Context, EventEmitter, Hsla,
    Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point as GpuiPoint, Rgba, ScrollWheelEvent, Size, Task, TouchPhase, Window, actions, black, px,
};

#[cfg(not(windows))]
use crate::alacritty::current_child_signal_mask;
pub use crate::alacritty::{OutputSink, ResizeSink};
pub use crate::hints::{HintKind, HintMatch};
pub use crate::terminal_settings::HintAction;

// Pure emulator -> snapshot helpers, re-exported so a caller that is not the
// GUI (the IPC endpoints, the terminal daemon, tests) can repaint a terminal
// without going through a window. Both only need a `Term` and never touch the
// window, the layout or the theme. They live in `terminal_core`, which has no
// gpui dependency at all, so the terminal daemon can use the exact same code.
pub use terminal_core::{last_non_empty_lines, make_screen_snapshot};

use crate::alacritty::{
    AlacrittyCell, AlacrittyGridIterator, AlacrittyHyperlink, AlacrittySearch, AlacrittyTerm,
    AlacrittyTermConfig, AlacrittyTermLock, HyperlinkMatch, OutputTap, PtySender, RegexSearches,
    ResizeTap, append_text_to_term, apply_config, clear_saved_screen, columns, content_text,
    current_command_input_text, current_line_input_text, display_offset, display_only_term_config,
    find_all_visible_links, find_from_terminal_point, full_content_range, last_command_input_text,
    last_command_output_range,
    last_command_output_text, last_prompt_mark as last_term_prompt_mark, make_content, new_term,
    open_pty, prompt_marks as term_prompt_marks, pty_options, pty_term_config, resize,
    screen_lines, scroll_display, scroll_to_point, scroll_to_point_aligned, search_matches,
    selection_text, set_default_cursor_style, set_selection as set_term_selection,
    set_text_options, shrink_to_used, smart_selection_range, spawn_event_loop,
    synchronized_updates, toggle_vi_mode as toggle_term_vi_mode, total_lines,
    update_selection as update_term_selection, update_selection_to_vi_cursor,
    update_vi_cursor_for_scroll, vi_goto_point, vi_motion,
};
use crate::mappings::colors::to_vte_rgb;
use crate::mappings::keys::{to_esc_str, to_esc_str_for_event};

/// Process-wide flag set by headless hosts (e.g. the eval CLI) that have no
/// controlling TTY. In such sandboxes PTY allocation and acquiring a
/// controlling terminal fail with `ENOTTY`, so when this is set terminals run
/// their command as a plain subprocess with piped output instead of through a
/// PTY. The normal editor leaves it unset to preserve the interactive PTY
/// experience.
#[derive(Clone, Copy, Default)]
pub struct HeadlessTerminal(pub bool);

impl gpui::Global for HeadlessTerminal {}

impl HeadlessTerminal {
    pub fn is_enabled(cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|headless| headless.0)
    }
}

#[derive(Clone, Copy, Debug)]
enum Scroll {
    Delta(i32),
    PageUp,
    PageDown,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug)]
enum ViMotion {
    Up,
    Down,
    Left,
    Right,
    First,
    Last,
    FirstOccupied,
    High,
    Middle,
    Low,
    WordLeft,
    WordRight,
    WordRightEnd,
    Bracket,
    ParagraphUp,
    ParagraphDown,
}

#[derive(Clone, Debug)]
pub struct Search {
    search: AlacrittySearch,
}

#[derive(Clone, Debug)]
struct Selection {
    ty: SelectionType,
    start: SelectionAnchor,
    end: SelectionAnchor,
    head: Point,
}

#[derive(Clone, Copy, Debug)]
struct SelectionAnchor {
    point: Point,
    side: SelectionSide,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SelectionSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SelectionType {
    Simple,
    Block,
    Semantic,
    Lines,
}

impl Selection {
    fn new(selection_type: SelectionType, point: Point, side: SelectionSide) -> Self {
        let anchor = SelectionAnchor { point, side };
        Self {
            ty: selection_type,
            start: anchor,
            end: anchor,
            head: point,
        }
    }

    fn simple_range(range: Range) -> Self {
        let mut selection = Self::new(SelectionType::Simple, range.start(), SelectionSide::Left);
        selection.update(range.end(), SelectionSide::Right);
        selection
    }

    fn update(&mut self, point: Point, side: SelectionSide) {
        self.end = SelectionAnchor { point, side };
        self.head = point;
    }
}

pub fn is_default_background_color(color: Color) -> bool {
    matches!(color, Color::Named(NamedColor::Background))
}

pub fn is_app_chosen_exact_color(color: Color) -> bool {
    matches!(color, Color::Spec(_) | Color::Indexed(16..=255))
}

pub type AnsiSpans = Vec<(StdRange<usize>, Option<Color>)>;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedAnsiText {
    pub text: String,
    pub foreground_spans: AnsiSpans,
    pub background_spans: AnsiSpans,
}

pub fn parse_ansi_text(input: &[u8]) -> ParsedAnsiText {
    let mut handler = StyledAnsiTextHandler::default();
    let mut processor = Processor::<StdSyncHandler>::default();
    processor.advance(&mut handler, input);
    handler.finish()
}

pub fn strip_ansi_text(input: &[u8]) -> String {
    let mut handler = PlainAnsiTextHandler::default();
    let mut processor = Processor::<StdSyncHandler>::default();
    processor.advance(&mut handler, input);
    handler.text
}

#[derive(Default)]
struct StyledAnsiTextHandler {
    text: String,
    foreground_spans: AnsiSpans,
    background_spans: AnsiSpans,
    current_foreground_range_start: usize,
    current_background_range_start: usize,
    current_foreground_color: Option<Color>,
    current_background_color: Option<Color>,
}

impl StyledAnsiTextHandler {
    fn finish(mut self) -> ParsedAnsiText {
        if self.current_foreground_range_start < self.text.len() {
            self.foreground_spans.push((
                self.current_foreground_range_start..self.text.len(),
                self.current_foreground_color,
            ));
        }

        if self.current_background_range_start < self.text.len() {
            self.background_spans.push((
                self.current_background_range_start..self.text.len(),
                self.current_background_color,
            ));
        }

        ParsedAnsiText {
            text: self.text,
            foreground_spans: self.foreground_spans,
            background_spans: self.background_spans,
        }
    }

    fn break_foreground_span(&mut self, color: Option<Color>) {
        self.foreground_spans.push((
            self.current_foreground_range_start..self.text.len(),
            self.current_foreground_color,
        ));
        self.current_foreground_color = color;
        self.current_foreground_range_start = self.text.len();
    }

    fn break_background_span(&mut self, color: Option<Color>) {
        self.background_spans.push((
            self.current_background_range_start..self.text.len(),
            self.current_background_color,
        ));
        self.current_background_color = color;
        self.current_background_range_start = self.text.len();
    }
}

impl Handler for StyledAnsiTextHandler {
    fn input(&mut self, c: char) {
        self.text.push(c);
    }

    fn linefeed(&mut self) {
        self.text.push('\n');
    }

    fn put_tab(&mut self, count: u16) {
        self.text.extend(std::iter::repeat_n('\t', count as usize));
    }

    fn terminal_attribute(&mut self, attr: Attr) {
        match attr {
            Attr::Foreground(color) => {
                self.break_foreground_span(Some(color));
            }
            Attr::Background(color) => {
                self.break_background_span(Some(color));
            }
            Attr::Reset => {
                self.break_foreground_span(None);
                self.break_background_span(None);
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct PlainAnsiTextHandler {
    text: String,
    line_start: usize,
}

impl Handler for PlainAnsiTextHandler {
    fn input(&mut self, c: char) {
        self.text.push(c);
    }

    fn linefeed(&mut self) {
        self.text.push('\n');
        self.line_start = self.text.len();
    }

    fn carriage_return(&mut self) {
        self.text.truncate(self.line_start);
    }

    fn put_tab(&mut self, count: u16) {
        self.text.extend(std::iter::repeat_n('\t', count as usize));
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Hyperlink {
    data: HyperlinkData,
}

#[derive(Debug, Clone, Eq, PartialEq)]
enum HyperlinkData {
    Alacritty(AlacrittyHyperlink),
    Owned { id: Option<Arc<str>>, uri: Arc<str> },
}

#[derive(Default, Debug, Clone, Eq, PartialEq)]
pub struct Cell {
    cell: AlacrittyCell,
}

pub struct RenderableCells<'a> {
    cells: AlacrittyGridIterator<'a>,
}

#[derive(Debug, Clone)]
pub struct IndexedCell {
    pub point: Point,
    pub cell: Cell,
}

impl Deref for IndexedCell {
    type Target = Cell;

    #[inline]
    fn deref(&self) -> &Cell {
        &self.cell
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Modes(u32);

impl Modes {
    pub const NONE: Self = Self(0);
    pub const APP_CURSOR: Self = Self(1 << 0);
    pub const APP_KEYPAD: Self = Self(1 << 1);
    pub const SHOW_CURSOR: Self = Self(1 << 2);
    pub const LINE_WRAP: Self = Self(1 << 3);
    pub const ORIGIN: Self = Self(1 << 4);
    pub const INSERT: Self = Self(1 << 5);
    pub const LINE_FEED_NEW_LINE: Self = Self(1 << 6);
    pub const FOCUS_IN_OUT: Self = Self(1 << 7);
    pub const ALTERNATE_SCROLL: Self = Self(1 << 8);
    pub const BRACKETED_PASTE: Self = Self(1 << 9);
    pub const SGR_MOUSE: Self = Self(1 << 10);
    pub const UTF8_MOUSE: Self = Self(1 << 11);
    pub const ALT_SCREEN: Self = Self(1 << 12);
    pub const MOUSE_REPORT_CLICK: Self = Self(1 << 13);
    pub const MOUSE_DRAG: Self = Self(1 << 14);
    pub const MOUSE_MOTION: Self = Self(1 << 15);
    pub const VI: Self = Self(1 << 16);
    /// Kitty keyboard protocol, flag 1: disambiguate escape codes.
    pub const KITTY_DISAMBIGUATE_ESC_CODES: Self = Self(1 << 17);
    /// Kitty keyboard protocol, flag 2: report press/repeat/release events.
    pub const KITTY_REPORT_EVENT_TYPES: Self = Self(1 << 18);
    /// Kitty keyboard protocol, flag 4: report shifted and base-layout keys.
    pub const KITTY_REPORT_ALTERNATE_KEYS: Self = Self(1 << 19);
    /// Kitty keyboard protocol, flag 8: report every key as an escape code.
    pub const KITTY_REPORT_ALL_KEYS_AS_ESC: Self = Self(1 << 20);
    /// Kitty keyboard protocol, flag 16: report the text generated by a key.
    pub const KITTY_REPORT_ASSOCIATED_TEXT: Self = Self(1 << 21);
    /// The application has enabled the kitty keyboard protocol (CSI u).
    ///
    /// This is the union of the individual enhancement flags; use
    /// [`Self::intersects`] to test whether any enhancement is active.
    pub const KITTY_KEYBOARD_PROTOCOL: Self = Self(
        Self::KITTY_DISAMBIGUATE_ESC_CODES.0
            | Self::KITTY_REPORT_EVENT_TYPES.0
            | Self::KITTY_REPORT_ALTERNATE_KEYS.0
            | Self::KITTY_REPORT_ALL_KEYS_AS_ESC.0
            | Self::KITTY_REPORT_ASSOCIATED_TEXT.0,
    );
    pub const MOUSE_MODE: Self =
        Self(Self::MOUSE_REPORT_CLICK.0 | Self::MOUSE_DRAG.0 | Self::MOUSE_MOTION.0);

    pub const fn empty() -> Self {
        Self::NONE
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

impl BitOr for Modes {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Modes {
    fn bitor_assign(&mut self, rhs: Self) {
        self.insert(rhs);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub shape: CursorShape,
    pub point: Point,
}

/// The kind of key event being sent to the PTY.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum KeyEventType {
    /// The key was pressed.
    #[default]
    Press,
    /// The key is being held down and the platform generated a repeat event.
    Repeat,
    /// The key was released.
    Release,
}

impl KeyEventType {
    /// The event-type field used by the kitty keyboard protocol.
    pub fn kitty_code(self) -> u8 {
        match self {
            Self::Press => 1,
            Self::Repeat => 2,
            Self::Release => 3,
        }
    }
}

/// Re-exported from `terminal_core` so the daemon resolves cursor shapes with
/// the same enum. The `From` conversion stays here because it maps a
/// settings type (which `terminal_core` must not depend on).
pub use terminal_core::CursorShape;

/// Maps the settings type onto the shared snapshot enum.
///
/// A `From` impl is not possible: `CursorShape` now lives in `terminal_core`,
/// which must not depend on `settings`, so neither type is local here.
pub fn snapshot_cursor_shape(shape: SettingsCursorShape) -> CursorShape {
    match shape {
        SettingsCursorShape::Block => CursorShape::Block,
        SettingsCursorShape::Underline => CursorShape::Underline,
        SettingsCursorShape::Bar => CursorShape::Bar,
        SettingsCursorShape::Hollow => CursorShape::HollowBlock,
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Point {
    pub line: i32,
    pub column: usize,
}

impl Point {
    pub fn new(line: i32, column: usize) -> Self {
        Self { line, column }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Range {
    start: Point,
    end: Point,
}

impl Range {
    pub fn new(start: Point, end: Point) -> Self {
        Self { start, end }
    }

    pub fn start(&self) -> Point {
        self.start
    }

    pub fn end(&self) -> Point {
        self.end
    }

    pub fn contains(&self, point: Point) -> bool {
        self.start <= point && point <= self.end
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelectionRange {
    pub start: Point,
    pub end: Point,
    pub is_block: bool,
}

impl SelectionRange {
    pub fn point_range(self) -> Range {
        Range::new(self.start, self.end)
    }

    /// Check whether a grid point lies within this selection, honoring the
    /// block-selection semantics of alacritty's `SelectionRange::contains`:
    /// for non-block selections the column bounds only constrain the first
    /// and last line.
    pub fn contains(&self, point: Point) -> bool {
        self.start.line <= point.line
            && self.end.line >= point.line
            && (self.start.column <= point.column
                || (self.start.line != point.line && !self.is_block))
            && (self.end.column >= point.column || (self.end.line != point.line && !self.is_block))
    }
}

// TODO: Un-pub
#[derive(Clone)]
pub struct Content {
    pub cells: Vec<IndexedCell>,
    pub images: Vec<IndexedImage>,
    pub mode: Modes,
    pub display_offset: usize,
    pub selection_text: Option<String>,
    pub selection: Option<SelectionRange>,
    pub cursor: Cursor,
    pub cursor_char: char,
    pub terminal_bounds: TerminalBounds,
    pub last_hovered_word: Option<HoveredWord>,
    pub scrolled_to_top: bool,
    pub scrolled_to_bottom: bool,
    pub bottom_row_occupied: bool,
}

/// An image placement on the terminal grid, ready for rendering.
#[derive(Clone, Debug)]
pub struct IndexedImage {
    /// Grid position of the placement's top-left cell.
    pub point: Point,
    /// Width of the placement in cells.
    pub cols: u16,
    /// Height of the placement in cells.
    pub rows: u16,
    /// Z-index; higher z-index images are painted on top.
    pub z: i32,
    /// Decoded RGBA image data.
    pub image: Arc<alacritty_terminal::graphics::Image>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HoveredWord {
    pub word: String,
    pub word_match: Range,
    pub id: usize,
}

/// The snapshot types live in `terminal_core` so the daemon can build them
/// without gpui; they are re-exported here to keep `terminal::` paths working.
pub use terminal_core::{ScreenCell, ScreenCursor, ScreenSnapshot};

impl Default for Content {
    fn default() -> Self {
        Content {
            cells: Default::default(),
            images: Default::default(),
            mode: Default::default(),
            display_offset: Default::default(),
            selection_text: Default::default(),
            selection: Default::default(),
            cursor: Cursor {
                shape: CursorShape::Block,
                point: Point::new(0, 0),
            },
            cursor_char: Default::default(),
            terminal_bounds: Default::default(),
            last_hovered_word: None,
            scrolled_to_top: false,
            scrolled_to_bottom: false,
            bottom_row_occupied: false,
        }
    }
}

#[derive(PartialEq, Eq)]
enum SelectionPhase {
    Selecting,
    Ended,
}

#[cfg(test)]
mod domain_tests {
    use super::*;

    #[test]
    fn strip_ansi_text_removes_ansi_and_handles_carriage_returns() {
        let cases = [
            ("no escape codes here\n", "no escape codes here\n"),
            ("\x1b[31mhello\x1b[0m", "hello"),
            ("\x1b[1;32mfoo\x1b[0m bar", "foo bar"),
            ("progress 10%\rprogress 100%\n", "progress 100%\n"),
        ];

        for (input, expected) in cases {
            assert_eq!(strip_ansi_text(input.as_bytes()), expected);
        }
    }

    #[test]
    fn parse_ansi_text_records_foreground_and_background_spans() {
        let parsed = parse_ansi_text(b"\x1b[31mred\x1b[44mblue-bg\x1b[0mplain");

        assert_eq!(parsed.text, "redblue-bgplain");
        assert_eq!(
            parsed.foreground_spans,
            vec![
                (0..0, None),
                (0..10, Some(Color::Named(NamedColor::Red))),
                (10..15, None),
            ]
        );
        assert_eq!(
            parsed.background_spans,
            vec![
                (0..3, None),
                (3..10, Some(Color::Named(NamedColor::Blue))),
                (10..15, None),
            ]
        );
    }

    #[test]
    fn terminal_cell_clone_shares_extra_storage() {
        let mut cell = Cell::default();
        cell.push_zerowidth('a');

        let clone = cell.clone();

        match (&cell.cell.extra, &clone.cell.extra) {
            (Some(extra), Some(clone_extra)) => assert!(Arc::ptr_eq(extra, clone_extra)),
            _ => panic!("expected extra storage on both cells"),
        }
    }
}

actions!(
    terminal,
    [
        /// Clears the terminal screen.
        Clear,
        /// Copies selected text to the clipboard.
        Copy,
        /// Pastes from the clipboard.
        Paste,
        /// Pastes the text from the clipboard.
        PasteText,
        /// Shows the character palette for special characters.
        ShowCharacterPalette,
        /// Searches for text in the terminal.
        SearchTest,
        /// Scrolls up by one line.
        ScrollLineUp,
        /// Scrolls down by one line.
        ScrollLineDown,
        /// Scrolls up by one page.
        ScrollPageUp,
        /// Scrolls down by one page.
        ScrollPageDown,
        /// Scrolls up by half a page.
        ScrollHalfPageUp,
        /// Scrolls down by half a page.
        ScrollHalfPageDown,
        /// Scrolls to the top of the terminal buffer.
        ScrollToTop,
        /// Scrolls to the bottom of the terminal buffer.
        ScrollToBottom,
        /// Toggles vi mode in the terminal.
        ToggleViMode,
        /// Lists visible hyperlinks and lets the user open one with the keyboard.
        OpenUrls,
        /// Selects all text in the terminal.
        SelectAll,
    ]
);

const DEBUG_TERMINAL_WIDTH: Pixels = px(500.);
const DEBUG_TERMINAL_HEIGHT: Pixels = px(30.);
const DEBUG_CELL_WIDTH: Pixels = px(5.);
const DEBUG_LINE_HEIGHT: Pixels = px(5.);

/// Inserts Zed-specific environment variables for terminal sessions.
/// Used by both local terminals and remote terminals (via SSH).
pub fn insert_zed_terminal_env(
    env: &mut HashMap<String, String>,
    version: &impl std::fmt::Display,
) {
    env.insert("ZED_TERM".to_string(), "true".to_string());
    env.insert("TERM_PROGRAM".to_string(), "zed".to_string());
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    env.insert("COLORTERM".to_string(), "truecolor".to_string());
    env.insert("TERM_PROGRAM_VERSION".to_string(), version.to_string());
}

/// Upward flowing events, for changing the title and such.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    TitleChanged,
    BreadcrumbsChanged,
    CloseTerminal,
    Bell,
    Wakeup,
    BlinkChanged(bool),
    SelectionsChanged,
    NewNavigationTarget(Option<MaybeNavigationTarget>),
    Open(MaybeNavigationTarget),
    /// A desktop notification was requested via `OSC 9` or `OSC 99`. The first
    /// two fields are the title/body, the last an optional progress value
    /// (0..=100, or `-1` for indeterminate progress).
    Notification(Option<String>, Option<String>, Option<i64>),
    /// The application asked to resize the OS window to a character grid
    /// (`CSI 8 ; rows ; columns t`).
    ResizeWindow {
        columns: usize,
        rows: usize,
    },
    /// The working directory reported via `OSC 7` changed. Re-read
    /// [`Terminal::working_directory`] to pick up the new value.
    CwdChanged,
    /// The shell reported that a command started (`OSC 133;C`). The previous
    /// command's exit status no longer applies to the running command.
    CommandStarted,
    /// The shell reported that a command finished (`OSC 133;D`), carrying its
    /// exit code if the shell provided one.
    LastCommandFinished(Option<i64>),
    /// A keystroke was accepted on the terminal's keyboard-input path (paste
    /// deliberately never emits this, to avoid large clipboard payloads
    /// fanning out to every terminal in a broadcast group). The panel relays
    /// it to the terminal's broadcast-group peers so each terminal interprets
    /// it in its own mode.
    UserInput(Keystroke, KeyEventType),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathLikeTarget {
    /// File system path, absolute or relative, existing or not.
    /// Might have line and column number(s) attached as `file.rs:1:23`
    pub maybe_path: String,
    /// Current working directory of the terminal
    pub terminal_dir: Option<PathBuf>,
}

/// A string inside terminal, potentially useful as a URI that can be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaybeNavigationTarget {
    /// HTTP, git, etc. string determined by the `URL_REGEX` regex.
    Url(String),
    /// File system path, absolute or relative, existing or not.
    /// Might have line and column number(s) attached as `file.rs:1:23`
    PathLike(PathLikeTarget),
}

#[derive(Clone)]
enum InternalEvent {
    Resize(TerminalBounds),
    Clear,
    // FocusNextMatch,
    Scroll(Scroll),
    ScrollToPoint(Point),
    /// Scroll so the point becomes the first visible row, instead of only
    /// scrolling when it is outside the viewport.
    ScrollToPointAligned(Point),
    SetSelection(Option<Selection>),
    UpdateSelection(GpuiPoint<Pixels>),
    FindHyperlink(GpuiPoint<Pixels>, bool),
    ProcessHyperlink(HyperlinkMatch, bool),
    // Whether keep selection when copy
    Copy(Option<bool>),
    // Vi mode events
    ToggleViMode,
    ViMotion(ViMotion),
    MoveViCursorToPoint(Point),
}

type ClipboardFormatter = Arc<dyn Fn(&str) -> String + Sync + Send + 'static>;
type ColorFormatter = Arc<dyn Fn(Rgb) -> String + Sync + Send + 'static>;
type TextAreaSizeFormatter = Arc<dyn Fn(TerminalBounds) -> String + Sync + Send + 'static>;

#[derive(Clone)]
pub(crate) enum TerminalBackendEvent {
    MouseCursorDirty,
    Title(String),
    ResetTitle,
    Notification(Option<String>, Option<String>, Option<i64>),
    ResizeWindow {
        columns: usize,
        rows: usize,
    },
    /// Working directory reported via `OSC 7`, with the URI authority (the host
    /// the shell ran on) when the shell provided one.
    Cwd {
        path: PathBuf,
        host: Option<String>,
    },
    ClipboardStore(String),
    ClipboardLoad(ClipboardFormatter),
    ColorRequest(usize, ColorFormatter),
    PtyWrite(String),
    TextAreaSizeRequest(TextAreaSizeFormatter),
    CursorBlinkingChange,
    Wakeup,
    Bell,
    Exit,
    ChildExit(ExitStatus),
    CommandStarted,
    CommandFinished(Option<i64>),
}

impl fmt::Debug for TerminalBackendEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::MouseCursorDirty => f.write_str("MouseCursorDirty"),
            Self::Title(title) => write!(f, "Title({title})"),
            Self::ResetTitle => f.write_str("ResetTitle"),
            Self::Notification(title, body, progress) => {
                write!(f, "Notification({title:?}, {body:?}, {progress:?})")
            }
            Self::ResizeWindow { columns, rows } => {
                write!(f, "ResizeWindow({columns}x{rows})")
            }
            Self::Cwd { path, host } => match host {
                Some(host) => write!(f, "Cwd({} on {host})", path.display()),
                None => write!(f, "Cwd({})", path.display()),
            },
            Self::ClipboardStore(data) => write!(f, "ClipboardStore({data})"),
            Self::ClipboardLoad(_) => f.write_str("ClipboardLoad"),
            Self::ColorRequest(index, _) => write!(f, "ColorRequest({index})"),
            Self::PtyWrite(output) => write!(f, "PtyWrite({output})"),
            Self::TextAreaSizeRequest(_) => f.write_str("TextAreaSizeRequest"),
            Self::CursorBlinkingChange => f.write_str("CursorBlinkingChange"),
            Self::Wakeup => f.write_str("Wakeup"),
            Self::Bell => f.write_str("Bell"),
            Self::Exit => f.write_str("Exit"),
            Self::ChildExit(status) => write!(f, "ChildExit({status})"),
            Self::CommandStarted => f.write_str("CommandStarted"),
            Self::CommandFinished(code) => write!(f, "CommandFinished({code:?})"),
        }
    }
}

enum PtyEvent {
    Event(TerminalBackendEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalBounds {
    pub cell_width: Pixels,
    pub line_height: Pixels,
    pub bounds: Bounds<Pixels>,
}

impl TerminalBounds {
    pub fn new(line_height: Pixels, cell_width: Pixels, bounds: Bounds<Pixels>) -> Self {
        TerminalBounds {
            cell_width,
            line_height,
            bounds,
        }
    }

    pub fn num_lines(&self) -> usize {
        // Tolerance to prevent f32 precision from losing a row:
        // `N * line_height / line_height` can be N-epsilon, which floor()
        // would round down, pushing the first line into invisible scrollback.
        let raw = self.bounds.size.height / self.line_height;
        raw.next_up().floor() as usize
    }

    pub fn num_columns(&self) -> usize {
        let raw = self.bounds.size.width / self.cell_width;
        raw.next_up().floor() as usize
    }

    pub fn height(&self) -> Pixels {
        self.bounds.size.height
    }

    pub fn width(&self) -> Pixels {
        self.bounds.size.width
    }

    pub fn cell_width(&self) -> Pixels {
        self.cell_width
    }

    pub fn line_height(&self) -> Pixels {
        self.line_height
    }
}

impl Default for TerminalBounds {
    fn default() -> Self {
        TerminalBounds::new(
            DEBUG_LINE_HEIGHT,
            DEBUG_CELL_WIDTH,
            Bounds {
                origin: GpuiPoint::default(),
                size: Size {
                    width: DEBUG_TERMINAL_WIDTH,
                    height: DEBUG_TERMINAL_HEIGHT,
                },
            },
        )
    }
}

fn normalize_terminal_bounds(mut bounds: TerminalBounds) -> TerminalBounds {
    bounds.bounds.size.height = cmp::max(bounds.line_height, bounds.height());
    bounds.bounds.size.width = cmp::max(bounds.cell_width, bounds.width());
    bounds
}

#[derive(Error, Debug)]
pub struct TerminalError {
    pub directory: Option<PathBuf>,
    pub program: Option<String>,
    pub args: Option<Vec<String>>,
    pub title_override: Option<String>,
    pub source: std::io::Error,
}

impl TerminalError {
    fn fmt_directory(&self) -> String {
        self.directory
            .clone()
            .map(|path| {
                match path
                    .into_os_string()
                    .into_string()
                    .map_err(|os_str| format!("<non-utf8 path> {}", os_str.to_string_lossy()))
                {
                    Ok(s) => s,
                    Err(s) => s,
                }
            })
            .unwrap_or_else(|| "<none specified>".to_string())
    }

    fn fmt_shell(&self) -> String {
        if let Some(title_override) = &self.title_override {
            format!(
                "{} {} ({})",
                self.program.as_deref().unwrap_or("<system defined shell>"),
                self.args.as_ref().into_iter().flatten().format(" "),
                title_override
            )
        } else {
            format!(
                "{} {}",
                self.program.as_deref().unwrap_or("<system defined shell>"),
                self.args.as_ref().into_iter().flatten().format(" ")
            )
        }
    }
}

impl Display for TerminalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dir_string: String = self.fmt_directory();
        let shell = self.fmt_shell();

        write!(
            f,
            "Working directory: {} Shell command: `{}`, IOError: {}",
            dir_string, shell, self.source
        )
    }
}

// https://github.com/alacritty/alacritty/blob/cb3a79dbf6472740daca8440d5166c1d4af5029e/extra/man/alacritty.5.scd?plain=1#L207-L213
const DEFAULT_SCROLL_HISTORY_LINES: usize = 10_000;
pub const MAX_SCROLL_HISTORY_LINES: usize = 100_000;
/// Upper bound for values configured through `terminal.max_scroll_history_lines`.
/// This is higher than [`MAX_SCROLL_HISTORY_LINES`] (which caps task output) so
/// interactive terminals can keep a much deeper history. It matches the
/// `unlimited_scroll_history` sentinel so that setting is never silently
/// clamped to a smaller value. History is allocated incrementally, so a large
/// limit does not reserve memory up front.
const MAX_CONFIGURED_SCROLL_HISTORY_LINES: usize =
    crate::terminal_settings::UNLIMITED_SCROLL_HISTORY_LINES;
static NEXT_INIT_COMMAND_STARTUP_MARKER_ID: AtomicU64 = AtomicU64::new(1);

const INIT_COMMAND_STARTUP_MARKER_PREFIX: &str = "__zed_init_command_ready_";
const INIT_COMMAND_STARTUP_MARKER_SUFFIX: &str = "__";
const INIT_COMMAND_STARTUP_MARKER_SEARCH_LINES: usize = 64;

fn init_command_startup_marker(marker_id: u64) -> String {
    format!("{INIT_COMMAND_STARTUP_MARKER_PREFIX}{marker_id}{INIT_COMMAND_STARTUP_MARKER_SUFFIX}")
}

fn init_command_startup_marker_command(shell_kind: ShellKind, marker_id: u64) -> String {
    // Split the marker across the command so its echo can't satisfy the
    // handshake; only the command's output contains the contiguous marker.
    match shell_kind {
        ShellKind::PowerShell | ShellKind::Pwsh => format!(
            "Write-Output ('{INIT_COMMAND_STARTUP_MARKER_PREFIX}' + '{marker_id}' + '{INIT_COMMAND_STARTUP_MARKER_SUFFIX}')"
        ),
        ShellKind::Cmd => {
            format!(
                "<nul set /p zed_init_ready={INIT_COMMAND_STARTUP_MARKER_PREFIX}&echo {marker_id}{INIT_COMMAND_STARTUP_MARKER_SUFFIX}"
            )
        }
        ShellKind::Nushell => {
            format!(
                "print $\"{INIT_COMMAND_STARTUP_MARKER_PREFIX}({marker_id}){INIT_COMMAND_STARTUP_MARKER_SUFFIX}\""
            )
        }
        ShellKind::Posix
        | ShellKind::Csh
        | ShellKind::Tcsh
        | ShellKind::Rc
        | ShellKind::Fish
        | ShellKind::Xonsh
        | ShellKind::Elvish => format!(
            "printf '%s%s%s\\n' {INIT_COMMAND_STARTUP_MARKER_PREFIX} {marker_id} {INIT_COMMAND_STARTUP_MARKER_SUFFIX}"
        ),
    }
}

pub struct TerminalBuilder {
    terminal: Terminal,
    events_rx: async_channel::Receiver<PtyEvent>,
}

impl TerminalBuilder {
    pub fn new_display_only(
        cursor_shape: SettingsCursorShape,
        alternate_scroll: AlternateScroll,
        max_scroll_history_lines: Option<usize>,
        window_id: u64,
        background_executor: &BackgroundExecutor,
        path_style: PathStyle,
    ) -> TerminalBuilder {
        Self::new_display_only_with_bounds(
            cursor_shape,
            alternate_scroll,
            max_scroll_history_lines,
            window_id,
            background_executor,
            path_style,
            TerminalBounds::default(),
        )
    }

    pub fn new_display_only_with_bounds(
        cursor_shape: SettingsCursorShape,
        alternate_scroll: AlternateScroll,
        max_scroll_history_lines: Option<usize>,
        window_id: u64,
        background_executor: &BackgroundExecutor,
        path_style: PathStyle,
        terminal_bounds: TerminalBounds,
    ) -> TerminalBuilder {
        let terminal_bounds = normalize_terminal_bounds(terminal_bounds);

        let scrolling_history = max_scroll_history_lines
            .unwrap_or(DEFAULT_SCROLL_HISTORY_LINES)
            .min(MAX_CONFIGURED_SCROLL_HISTORY_LINES);
        let config = display_only_term_config(scrolling_history, cursor_shape);

        let (events_tx, events_rx) = async_channel::bounded(1024);
        let output_tap = OutputTap::default();
        let term = new_term(
            &config,
            terminal_bounds,
            events_tx,
            output_tap.clone(),
            alternate_scroll,
        );

        let terminal = Terminal {
            content_dirty: true,
            task: None,
            terminal_type: TerminalType::DisplayOnly,
            subprocess: None,
            completion_tx: None,
            term,
            output_tap,
            input_tap: OutputTap::default(),
            resize_tap: ResizeTap::default(),
            term_config: config,
            output_processor: Processor::<StdSyncHandler>::new(),
            title_override: None,
            events: VecDeque::with_capacity(10),
            last_content: Content {
                terminal_bounds,
                ..Default::default()
            },
            last_mouse: None,
            mouse_down_position: None,
            matches: Vec::new(),
            image_cache: HashMap::default(),

            selection_head: None,
            breadcrumb_text: String::new(),
            scroll_px: px(0.),
            next_link_id: 0,
            selection_phase: SelectionPhase::Ended,
            hyperlink_regex_searches: RegexSearches::default(),
            vi_mode_enabled: false,
            is_remote_terminal: false,
            osc7_cwd: None,
            osc7_host: None,
            ssh_destination: None,
            ssh_command_hint: None,
            command_depth: 0,
            remote_osc7_seen: false,
            local_osc7_after_remote: false,
            block_selection_pressed: false,
            last_exit_code: None,
            last_mouse_move_time: Instant::now(),
            last_hyperlink_search_position: None,
            mouse_down_hyperlink: None,
            #[cfg(windows)]
            shell_program: None,
            activation_script: Vec::new(),
            template: CopyTemplate {
                shell: Shell::System,
                env: HashMap::default(),
                cursor_shape,
                alternate_scroll,
                max_scroll_history_lines,
                path_hyperlink_regexes: Vec::default(),
                path_hyperlink_timeout_ms: 0,
                window_id,
            },
            child_exited: None,
            reported_exit_code: None,
            keyboard_input_sent: false,
            init_command_startup_marker: None,
            init_command_startup_tx: None,
            event_loop_task: Task::ready(Ok(())),
            background_executor: background_executor.clone(),
            path_style,
            #[cfg(any(test, feature = "test-support"))]
            input_log: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            pty_write_log: Default::default(),
        };

        TerminalBuilder {
            terminal,
            events_rx,
        }
    }

    /// Build a display-only terminal at the source session's grid size.
    ///
    /// Replay and live PTY output contain width-dependent cursor sequences. If
    /// they are parsed at the builder's debug default instead of the size the
    /// program actually used, those sequences can wrap differently and leave a
    /// later prompt stranded to the right of the screen.
    pub fn new_display_only_with_grid_size(
        cursor_shape: SettingsCursorShape,
        alternate_scroll: AlternateScroll,
        max_scroll_history_lines: Option<usize>,
        window_id: u64,
        background_executor: &BackgroundExecutor,
        path_style: PathStyle,
        columns: usize,
        rows: usize,
    ) -> TerminalBuilder {
        let bounds = if columns == 0 || rows == 0 {
            TerminalBounds::default()
        } else {
            let mut bounds = TerminalBounds::default();
            bounds.bounds.size.width = bounds.cell_width * columns;
            bounds.bounds.size.height = bounds.line_height * rows;
            bounds
        };
        Self::new_display_only_with_bounds(
            cursor_shape,
            alternate_scroll,
            max_scroll_history_lines,
            window_id,
            background_executor,
            path_style,
            bounds,
        )
    }

    pub fn new(
        working_directory: Option<PathBuf>,
        task: Option<TaskState>,
        shell: Shell,
        mut env: HashMap<String, String>,
        cursor_shape: SettingsCursorShape,
        alternate_scroll: AlternateScroll,
        max_scroll_history_lines: Option<usize>,
        path_hyperlink_regexes: Vec<String>,
        path_hyperlink_timeout_ms: u64,
        is_remote_terminal: bool,
        window_id: u64,
        completion_tx: Option<Sender<Option<ExitStatus>>>,
        cx: &App,
        mut activation_script: Vec<String>,
        path_style: PathStyle,
    ) -> Task<Result<TerminalBuilder>> {
        let version = release_channel::AppVersion::global(cx);
        let background_executor = cx.background_executor().clone();
        // Headless hosts (e.g. the eval CLI) have no controlling TTY, so PTY
        // allocation / acquiring a controlling terminal fails with `ENOTTY`.
        // When set, run the command as a plain subprocess instead.
        let no_pty = HeadlessTerminal::is_enabled(cx);
        #[cfg(not(windows))]
        let child_signal_mask = match current_child_signal_mask()
            .context("failed to capture terminal child signal mask")
        {
            Ok(signal_mask) => Some(signal_mask),
            Err(error) => return Task::ready(Err(error)),
        };
        // Computed on the calling thread, since settings can only be read
        // outside the spawned future. Only regular interactive terminals get
        // the integration: task runs are non-interactive, and the headless
        // (`no_pty`) path never renders a prompt.
        let inject_shell_integration = task.is_none()
            && !no_pty
            && TerminalSettings::try_get(cx).is_some_and(|settings| settings.shell_integration);
        // The CLI shims are independent of shell integration: `terry` should
        // resolve in any interactive terminal the app opens.
        let inject_cli_path = task.is_none() && !no_pty;
        let clipboard_read =
            TerminalSettings::try_get(cx).is_some_and(|settings| settings.clipboard_read);
        let fut = async move {
            // Remove SHLVL so the spawned shell initializes it to 1, matching
            // the behavior of standalone terminal emulators like iTerm2/Kitty/Alacritty.
            env.remove("SHLVL");

            // Launchers (IDEs, agent shells) commonly inject pager overrides
            // such as `GIT_PAGER=cat` that disable interactive paging. Never
            // forward them into terminals: the spawned shell re-reads the
            // user's dotfiles, so a genuine pager configuration still applies,
            // and commands like `git log` keep paging through `less` (space to
            // scroll) like in a standalone terminal emulator.
            util::shell_env::remove_pager_disabling_overrides(&mut env);

            // If the parent environment doesn't have a locale set
            // (As is the case when launched from a .app on MacOS),
            // and the Project doesn't have a locale set, then
            // set a fallback for our child environment to use.
            if std::env::var("LANG").is_err() {
                env.entry("LANG".to_string())
                    .or_insert_with(|| "en_US.UTF-8".to_string());
            }

            insert_zed_terminal_env(&mut env, &version);
            // Point the built-in coding agent at the theme Terry is painting
            // with, so `tom` comes up in the terminal's own colors.
            crate::agent_theme::insert_agent_theme_env(&mut env);

            if inject_cli_path {
                if let Err(error) = shell_integration::inject_cli_path_env(&mut env) {
                    log::warn!("Failed to expose the terry CLI in PATH: {error:#}");
                }
            }

            #[derive(Default)]
            struct ShellParams {
                program: String,
                args: Option<Vec<String>>,
                title_override: Option<String>,
            }

            impl ShellParams {
                fn new(
                    program: String,
                    args: Option<Vec<String>>,
                    title_override: Option<String>,
                ) -> Self {
                    log::debug!("Using {program} as shell");
                    Self {
                        program,
                        args,
                        title_override,
                    }
                }
            }

            let shell_params = match shell.clone() {
                Shell::System => {
                    if cfg!(windows) {
                        Some(ShellParams::new(
                            util::shell::get_windows_system_shell(),
                            None,
                            None,
                        ))
                    } else {
                        None
                    }
                }
                Shell::Program(program) => Some(ShellParams::new(program, None, None)),
                Shell::WithArguments {
                    program,
                    args,
                    title_override,
                } => Some(ShellParams::new(program, Some(args), title_override)),
            };
            let terminal_title_override =
                shell_params.as_ref().and_then(|e| e.title_override.clone());

            #[cfg(windows)]
            let shell_program = shell_params.as_ref().map(|params| {
                use util::ResultExt;

                Self::resolve_path(&params.program)
                    .log_err()
                    .unwrap_or(params.program.clone())
            });

            // Note: when remoting, this shell_kind will scrutinize `ssh` or
            // `wsl.exe` as a shell and fall back to posix or powershell based on
            // the compilation target. This is fine right now due to the restricted
            // way we use the return value, but would become incorrect if we
            // supported remoting into windows.
            let shell_kind = shell.shell_kind(cfg!(windows));

            // Terry shell integration: inject environment variables so
            // supported shells load our scripts, which emit OSC 133 prompt
            // marks and OSC 7 working directory reports. Shells that cannot be
            // configured through the environment (PowerShell, Nushell) get an
            // activation command that is typed into the freshly spawned shell.
            if inject_shell_integration {
                let integration_program = match &shell_params {
                    Some(params) => params.program.clone(),
                    None => util::shell::get_system_shell(),
                };
                match shell_integration::inject_shell_integration_env(
                    &mut env,
                    &integration_program,
                ) {
                    Ok(commands) => activation_script.extend(commands),
                    Err(error) => {
                        log::warn!("Failed to set up shell integration: {error:#}");
                    }
                }
            }

            let scrolling_history = if task.is_some() {
                // Tasks like `cargo build --all` may produce a lot of output, ergo allow maximum scrolling.
                // After the task finishes, we do not allow appending to that terminal, so small tasks output should not
                // cause excessive memory usage over time.
                MAX_SCROLL_HISTORY_LINES
            } else {
                max_scroll_history_lines
                    .unwrap_or(DEFAULT_SCROLL_HISTORY_LINES)
                    .min(MAX_CONFIGURED_SCROLL_HISTORY_LINES)
            };
            let config = pty_term_config(scrolling_history, cursor_shape, clipboard_read);

            //Spawn a task so the Alacritty EventLoop (or the subprocess reader) can communicate with us
            //TODO: Remove with a bounded sender which can be dispatched on &self
            let (events_tx, events_rx) = async_channel::bounded(1024);
            let output_tap = OutputTap::default();
            //Set up the terminal...
            let term = new_term(
                &config,
                TerminalBounds::default(),
                events_tx.clone(),
                output_tap.clone(),
                alternate_scroll,
            );

            // When `no_pty` is set (headless hosts), run the task as a plain
            // subprocess and pump its piped output into the same emulator the
            // PTY path would feed.
            let (terminal_type, subprocess) = if no_pty {
                let (program, args) = match &shell_params {
                    Some(params) => (
                        params.program.clone(),
                        params.args.clone().unwrap_or_default(),
                    ),
                    None => (util::shell::get_system_shell(), Vec::new()),
                };
                let subprocess = match spawn_task_subprocess(
                    program,
                    args,
                    env.clone(),
                    working_directory.clone(),
                    term.clone(),
                    events_tx,
                    &background_executor,
                ) {
                    Ok(subprocess) => subprocess,
                    Err(error) => {
                        bail!(TerminalError {
                            directory: working_directory,
                            program: shell_params.as_ref().map(|params| params.program.clone()),
                            args: shell_params.as_ref().and_then(|params| params.args.clone()),
                            title_override: terminal_title_override,
                            source: std::io::Error::other(format!("{error:#}")),
                        });
                    }
                };
                (TerminalType::DisplayOnly, Some(subprocess))
            } else {
                let alacritty_shell = shell_params.as_ref().map(|params| {
                    (
                        params.program.clone(),
                        params.args.clone().unwrap_or_default(),
                    )
                });
                let pty_options = pty_options(
                    alacritty_shell,
                    working_directory.clone(),
                    env.clone(),
                    // We pass in the foreground thread's signal mask to the child process via pty_options,
                    // so terminal construction can run on a background thread without breaking Ctrl-C and other signals
                    // otherwise the terminal would inherit the background executor's signal mask which blocks
                    // some terminal signals
                    #[cfg(not(windows))]
                    child_signal_mask,
                    #[cfg(windows)]
                    shell_kind.tty_escape_args(),
                );

                //Setup the pty...
                let pty = match open_pty(&pty_options, TerminalBounds::default(), window_id) {
                    Ok(pty) => pty,
                    Err(error) => {
                        bail!(TerminalError {
                            directory: working_directory,
                            program: shell_params.as_ref().map(|params| params.program.clone()),
                            args: shell_params.as_ref().and_then(|params| params.args.clone()),
                            title_override: terminal_title_override,
                            source: error,
                        });
                    }
                };

                let pty_info = PtyProcessInfo::new(ProcessIdGetter::from(&pty));

                //And connect them together
                let pty_tx = spawn_event_loop(
                    term.clone(),
                    events_tx,
                    output_tap.clone(),
                    pty,
                    pty_options.drain_on_exit,
                )?;

                (
                    TerminalType::Pty {
                        pty_tx,
                        info: Arc::new(pty_info),
                    },
                    None,
                )
            };

            let no_task = task.is_none();
            let terminal = Terminal {
                content_dirty: true,
                task,
                terminal_type,
                output_tap,
                input_tap: OutputTap::default(),
                resize_tap: ResizeTap::default(),
                subprocess,
                completion_tx,
                term,
                term_config: config,
                output_processor: Processor::<StdSyncHandler>::new(),
                title_override: terminal_title_override,
                events: VecDeque::with_capacity(10), //Should never get this high.
                last_content: Default::default(),
                last_mouse: None,
                mouse_down_position: None,
                matches: Vec::new(),
                image_cache: HashMap::default(),

                selection_head: None,
                breadcrumb_text: String::new(),
                scroll_px: px(0.),
                next_link_id: 0,
                selection_phase: SelectionPhase::Ended,
                hyperlink_regex_searches: RegexSearches::new(
                    &path_hyperlink_regexes,
                    path_hyperlink_timeout_ms,
                ),
                vi_mode_enabled: false,
                is_remote_terminal,
                osc7_cwd: None,
                osc7_host: None,
                ssh_destination: None,
                ssh_command_hint: None,
                command_depth: 0,
                remote_osc7_seen: false,
                local_osc7_after_remote: false,
                block_selection_pressed: false,
                last_exit_code: None,
                last_mouse_move_time: Instant::now(),
                last_hyperlink_search_position: None,
                mouse_down_hyperlink: None,
                #[cfg(windows)]
                shell_program,
                activation_script: activation_script.clone(),
                template: CopyTemplate {
                    shell,
                    env,
                    cursor_shape,
                    alternate_scroll,
                    max_scroll_history_lines,
                    path_hyperlink_regexes,
                    path_hyperlink_timeout_ms,
                    window_id,
                },
                child_exited: None,
                reported_exit_code: None,
                keyboard_input_sent: false,
                init_command_startup_marker: None,
                init_command_startup_tx: None,
                event_loop_task: Task::ready(Ok(())),
                background_executor,
                path_style,
                #[cfg(any(test, feature = "test-support"))]
                input_log: Vec::new(),
                #[cfg(any(test, feature = "test-support"))]
                pty_write_log: Default::default(),
            };

            if !activation_script.is_empty() && no_task {
                for activation_script in activation_script {
                    terminal.write_to_pty(activation_script.into_bytes());
                    // Simulate enter key press
                    // NOTE(PowerShell): using `\r\n` will put PowerShell in a continuation mode (infamous >> character)
                    // and generally mess up the rendering.
                    terminal.write_to_pty(b"\x0d");
                }
                // In order to clear the screen at this point, we have two options:
                // 1. We can send a shell-specific command such as "clear" or "cls"
                // 2. We can "echo" a marker message that we will then catch when handling a Wakeup event
                //    and clear the screen using `terminal.clear()` method
                // We cannot issue a `terminal.clear()` command at this point as alacritty is evented
                // and while we have sent the activation script to the pty, it will be executed asynchronously.
                // Therefore, we somehow need to wait for the activation script to finish executing before we
                // can proceed with clearing the screen.
                terminal.write_to_pty(shell_kind.clear_screen_command().as_bytes());
                // Simulate enter key press
                terminal.write_to_pty(b"\x0d");
            }

            Ok(TerminalBuilder {
                terminal,
                events_rx,
            })
        };
        cx.background_spawn(fut)
    }

    pub fn subscribe(mut self, cx: &Context<Terminal>) -> Terminal {
        //Event loop
        self.terminal.event_loop_task = cx.spawn(async move |terminal, cx| {
            while let Ok(event) = self.events_rx.recv().await {
                terminal.update(cx, |terminal, cx| {
                    //Process the first event immediately for lowered latency
                    terminal.process_pty_event(event, cx);
                })?;

                'outer: loop {
                    let mut events = Vec::new();

                    #[cfg(any(test, feature = "test-support"))]
                    let mut timer = cx.background_executor().simulate_random_delay().fuse();
                    #[cfg(not(any(test, feature = "test-support")))]
                    let mut timer = cx
                        .background_executor()
                        .timer(std::time::Duration::from_millis(4))
                        .fuse();

                    let mut wakeup = false;
                    loop {
                        futures::select_biased! {
                            _ = timer => break,
                            event = self.events_rx.recv().fuse() => {
                                if let Ok(event) = event {
                                    if matches!(event, PtyEvent::Event(TerminalBackendEvent::Wakeup))
                                    {
                                        wakeup = true;
                                    } else {
                                        events.push(event);
                                    }

                                    if events.len() > 100 {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                            },
                        }
                    }

                    if events.is_empty() && !wakeup {
                        yield_now().await;
                        break 'outer;
                    }

                    terminal.update(cx, |this, cx| {
                        if wakeup {
                            this.process_event(TerminalBackendEvent::Wakeup, cx);
                        }

                        for event in events {
                            this.process_pty_event(event, cx);
                        }
                    })?;
                    yield_now().await;
                }
            }
            anyhow::Ok(())
        });
        self.terminal
    }

    #[cfg(windows)]
    fn resolve_path(path: &str) -> Result<String> {
        use windows::Win32::Storage::FileSystem::SearchPathW;
        use windows::core::HSTRING;

        let path = if path.starts_with(r"\\?\") || !path.contains(&['/', '\\']) {
            path.to_string()
        } else {
            r"\\?\".to_string() + path
        };

        let required_length = unsafe { SearchPathW(None, &HSTRING::from(&path), None, None, None) };
        let mut buf = vec![0u16; required_length as usize];
        let size = unsafe { SearchPathW(None, &HSTRING::from(&path), None, Some(&mut buf), None) };

        Ok(String::from_utf16(&buf[..size as usize])?)
    }
}

enum TerminalType {
    Pty {
        pty_tx: PtySender,
        info: Arc<PtyProcessInfo>,
    },
    DisplayOnly,
}

pub struct Terminal {
    terminal_type: TerminalType,
    /// Set for non-PTY terminals (see [`HeadlessTerminal`]); owns the spawned
    /// subprocess and the task pumping its output into the grid.
    subprocess: Option<SubprocessHandle>,
    completion_tx: Option<Sender<Option<ExitStatus>>>,
    term: Arc<AlacrittyTermLock>,
    term_config: AlacrittyTermConfig,
    /// Tap for raw PTY output, used by session recording.
    output_tap: OutputTap,
    /// Optional sink for keyboard input. When set, input is delivered here
    /// instead of the PTY, which lets a terminal mirror a remote session (for
    /// example tmux in control mode).
    input_tap: OutputTap,
    /// Optional sink for grid size changes, used by mirror terminals that have
    /// no PTY of their own to resize.
    resize_tap: ResizeTap,
    output_processor: Processor<StdSyncHandler>,
    events: VecDeque<InternalEvent>,
    /// This is only used for mouse mode cell change detection
    last_mouse: Option<(Point, SelectionSide)>,
    /// Window-relative position of the most recent left mouse-down. Used to
    /// apply a drag threshold before starting a selection (see #58970).
    mouse_down_position: Option<GpuiPoint<Pixels>>,
    pub matches: Vec<Range>,
    pub last_content: Content,
    pub content_dirty: bool,
    pub selection_head: Option<Point>,

    /// Cache of GPU-ready images keyed by (graphics image id, generation).
    image_cache: HashMap<(u64, u64), Arc<gpui::RenderImage>>,

    pub breadcrumb_text: String,
    title_override: Option<String>,
    scroll_px: Pixels,
    next_link_id: usize,
    selection_phase: SelectionPhase,
    hyperlink_regex_searches: RegexSearches,
    task: Option<TaskState>,
    vi_mode_enabled: bool,
    is_remote_terminal: bool,
    /// Working directory reported by the shell via `OSC 7`. Used for remote
    /// terminals where the client cannot inspect the remote shell's process.
    osc7_cwd: Option<PathBuf>,
    /// Host the shell that reported `osc7_cwd` ran on. A remote (SSH) connection
    /// reports the remote host here, which is how callers tell a remote
    /// directory from a local one.
    osc7_host: Option<String>,
    /// Destination of the SSH connection this terminal was launched with, for
    /// terminals whose processes are not visible from here (session hosts).
    ssh_destination: Option<String>,
    /// Destination inferred from the local `ssh` command currently running.
    /// This covers daemon-backed terminals without remote `OSC 7` integration.
    ssh_command_hint: Option<SshCommandHint>,
    /// Nesting depth of `OSC 133;C` commands. Remote-shell commands nest inside
    /// the local `ssh` command, so the hint survives until the outer command ends.
    command_depth: usize,
    /// Whether `OSC 7` has ever reported a directory from another host, i.e. the
    /// remote shell is known to be running.
    remote_osc7_seen: bool,
    /// Whether a *local* directory was reported after the remote one, i.e. the
    /// SSH connection has been closed and the shell is local again.
    local_osc7_after_remote: bool,
    /// Exit code of the most recently finished shell-integration command
    /// (`OSC 133;D`), if the shell reported one.
    last_exit_code: Option<i64>,
    last_mouse_move_time: Instant,
    last_hyperlink_search_position: Option<GpuiPoint<Pixels>>,
    mouse_down_hyperlink: Option<HyperlinkMatch>,
    /// Whether the current mouse press started an Alt block selection. The
    /// matching release must not be reported to the application, since the
    /// press was not either.
    block_selection_pressed: bool,
    #[cfg(windows)]
    shell_program: Option<String>,
    template: CopyTemplate,
    activation_script: Vec<String>,
    child_exited: Option<ExitStatus>,
    /// Exit code reported by a session host (the terminal daemon), which owns
    /// the child process and never hands it to this emulator.
    reported_exit_code: Option<i32>,
    keyboard_input_sent: bool,
    init_command_startup_marker: Option<String>,
    init_command_startup_tx: Option<Sender<()>>,
    event_loop_task: Task<Result<(), anyhow::Error>>,
    background_executor: BackgroundExecutor,
    path_style: PathStyle,
    #[cfg(any(test, feature = "test-support"))]
    input_log: Vec<Vec<u8>>,
    #[cfg(any(test, feature = "test-support"))]
    pty_write_log: std::cell::RefCell<Vec<Vec<u8>>>,
}

struct CopyTemplate {
    shell: Shell,
    env: HashMap<String, String>,
    cursor_shape: SettingsCursorShape,
    alternate_scroll: AlternateScroll,
    max_scroll_history_lines: Option<usize>,
    path_hyperlink_regexes: Vec<String>,
    path_hyperlink_timeout_ms: u64,
    window_id: u64,
}

#[derive(Debug)]
pub struct TaskState {
    pub status: TaskStatus,
    pub completion_rx: Receiver<Option<ExitStatus>>,
    pub spawned_task: SpawnInTerminal,
}

/// A status of the current terminal tab's task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    /// The task had been started, but got cancelled or somehow otherwise it did not
    /// report its exit code before the terminal event loop was shut down.
    Unknown,
    /// The task is started and running currently.
    Running,
    /// After the start, the task stopped running and reported its error code back.
    Completed { success: bool },
}

impl TaskStatus {
    fn register_terminal_exit(&mut self) {
        if self == &Self::Running {
            *self = Self::Unknown;
        }
    }

    fn register_task_exit(&mut self, error_code: i32) {
        *self = TaskStatus::Completed {
            success: error_code == 0,
        };
    }
}

const FIND_HYPERLINK_THROTTLE_PX: Pixels = px(5.0);

/// Minimum pointer movement before a left click begins a selection. This keeps
/// a click that jitters by a pixel or two (such as the window-focusing click)
/// from starting a selection and, with `copy_on_select` enabled, clobbering the
/// clipboard. Mirrors the drag threshold used by gpui's `div` element.
const SELECTION_DRAG_THRESHOLD: f64 = 2.0;

impl Terminal {
    fn process_pty_event(&mut self, event: PtyEvent, cx: &mut Context<Self>) {
        match event {
            PtyEvent::Event(event) => self.process_event(event, cx),
        }
    }

    fn process_event(&mut self, event: TerminalBackendEvent, cx: &mut Context<Self>) {
        match event {
            TerminalBackendEvent::Title(title) => {
                // ignore default shell program title change as windows always sends those events
                // and it would end up showing the shell executable path in breadcrumbs
                #[cfg(windows)]
                if self
                    .shell_program
                    .as_ref()
                    .map(|e| *e == title)
                    .unwrap_or(false)
                {
                    return;
                }

                self.breadcrumb_text = title;
                cx.emit(Event::BreadcrumbsChanged);
            }
            TerminalBackendEvent::ResetTitle => {
                self.breadcrumb_text = String::new();
                cx.emit(Event::BreadcrumbsChanged);
            }
            TerminalBackendEvent::Notification(title, body, progress) => {
                cx.emit(Event::Notification(title, body, progress));
            }
            TerminalBackendEvent::ResizeWindow { columns, rows } => {
                cx.emit(Event::ResizeWindow { columns, rows });
            }
            TerminalBackendEvent::Cwd { path, host } => {
                let host_changed = self.osc7_host != host;
                let path_changed = self.osc7_cwd.as_ref() != Some(&path);
                match host.as_deref() {
                    // A report from another machine means the remote shell is
                    // up; a report from this one means the SSH connection is
                    // gone (or has not started yet).
                    Some(host) if !is_local_hostname(host) => {
                        self.remote_osc7_seen = true;
                        self.local_osc7_after_remote = false;
                    }
                    _ if self.remote_osc7_seen => {
                        self.local_osc7_after_remote = true;
                        self.ssh_command_hint = None;
                        self.command_depth = 0;
                    }
                    _ => {}
                }
                self.osc7_host = host;
                if path_changed {
                    self.osc7_cwd = Some(path);
                }
                if path_changed || host_changed {
                    cx.emit(Event::CwdChanged);
                }
            }
            TerminalBackendEvent::ClipboardStore(data) => {
                cx.write_to_clipboard(ClipboardItem::new_string(data))
            }
            TerminalBackendEvent::ClipboardLoad(format) => {
                self.write_to_pty(
                    match &cx.read_from_clipboard().and_then(|item| item.text()) {
                        // The terminal only supports pasting strings, not images.
                        Some(text) => format(text),
                        _ => format(""),
                    }
                    .into_bytes(),
                )
            }
            TerminalBackendEvent::PtyWrite(out) => self.write_to_pty(out.into_bytes()),
            TerminalBackendEvent::TextAreaSizeRequest(format) => {
                self.write_to_pty(format(self.last_content.terminal_bounds).into_bytes())
            }
            TerminalBackendEvent::CursorBlinkingChange => {
                let terminal = self.term.lock();
                let blinking = terminal.cursor_style().blinking;
                cx.emit(Event::BlinkChanged(blinking));
            }
            TerminalBackendEvent::Bell => {
                cx.emit(Event::Bell);
            }
            TerminalBackendEvent::Exit => self.register_task_finished(None, cx),
            TerminalBackendEvent::MouseCursorDirty => {
                // The renderer reads the OSC 22 pointer shape from the term.
                cx.notify();
            }
            TerminalBackendEvent::Wakeup => {
                self.content_dirty = true;
                self.detect_init_command_startup_marker();
                // `DECSET 2026` (synchronized output) tells us the application
                // is painting a frame and will signal the end with `DECRST
                // 2026`. Hold the repaint so we don't render a partial update;
                // the Wakeup that follows the reset repaints the full frame.
                let synchronized = {
                    let term = self.term.lock_unfair();
                    synchronized_updates(&term)
                };
                if !synchronized {
                    cx.emit(Event::Wakeup);
                }

                if let TerminalType::Pty { info, .. } = &self.terminal_type {
                    info.emit_title_changed_if_changed(cx);
                }
            }
            TerminalBackendEvent::ColorRequest(index, format) => {
                // It's important that the color request is processed here to retain relative order
                // with other PTY writes. Otherwise applications might witness out-of-order
                // responses to requests. For example: An application sending `OSC 11 ; ? ST`
                // (color request) followed by `CSI c` (request device attributes) would receive
                // the response to `CSI c` first.
                // Instead of locking, we could store the colors in `self.last_content`. But then
                // we might respond with out of date value if a "set color" sequence is immediately
                // followed by a color request sequence.

                let color = self.term.lock().colors()[index]
                    .unwrap_or_else(|| to_vte_rgb(get_color_at_index(index, cx.theme().as_ref())));
                self.write_to_pty(format(color).into_bytes());
            }
            TerminalBackendEvent::ChildExit(exit_status) => {
                self.register_task_finished(Some(exit_status), cx);
            }
            TerminalBackendEvent::CommandStarted => {
                self.last_exit_code = None;
                self.command_depth = self.command_depth.saturating_add(1);
                if self.ssh_command_hint.is_none()
                    && let Some(command) = self.running_command_text()
                    && let Some(destination) = ssh_destination_from_command_text(
                        &command,
                        self.shell().shell_kind(self.path_style.is_windows()),
                    )
                {
                    self.ssh_command_hint = Some(SshCommandHint {
                        destination,
                        depth: self.command_depth,
                    });
                }
                // The command the user just submitted may not have replaced the
                // shell as the PTY's foreground process yet, and the process
                // snapshot is otherwise refreshed only by terminal output. A
                // typed `ssh host` is silent while connecting, so without these
                // reads the status bar kept showing a local shell until the
                // login banner arrived (or never, when the server said
                // nothing). Poll briefly instead of reading once: the shell may
                // take a moment to `exec` the child, and the child itself may
                // print nothing at all.
                if let TerminalType::Pty { info, .. } = &self.terminal_type {
                    info.emit_title_changed_if_changed(cx);
                    let info = info.clone();
                    cx.spawn(async move |terminal, cx| {
                        for delay in [120u64, 300, 600, 1200] {
                            cx.background_executor()
                                .timer(Duration::from_millis(delay))
                                .await;
                            let keep_going = terminal.update(cx, |terminal, cx| {
                                info.emit_title_changed_if_changed(cx);
                                !terminal.has_exited()
                            });
                            if !keep_going.unwrap_or(false) {
                                return;
                            }
                        }
                    })
                    .detach();
                }
                cx.emit(Event::CommandStarted);
            }
            TerminalBackendEvent::CommandFinished(code) => {
                let completed_depth = self.command_depth;
                self.command_depth = self.command_depth.saturating_sub(1);
                if self
                    .ssh_command_hint
                    .as_ref()
                    .is_some_and(|hint| hint.depth >= completed_depth)
                {
                    self.ssh_command_hint = None;
                }
                // Shell integration reports this when a foreground command has
                // returned to the prompt. Reset modes here as well as on child
                // exit: an SSH connection can disappear without the local shell
                // exiting, leaving kitty keyboard protocol enabled so every
                // keystroke is emitted as a CSI-u sequence.
                self.term.lock().reset_modes();
                self.content_dirty = true;
                self.last_exit_code = code;
                cx.emit(Event::LastCommandFinished(code));
                cx.emit(Event::Wakeup);
            }
        }
    }

    pub fn selection_started(&self) -> bool {
        self.selection_phase == SelectionPhase::Selecting
    }

    fn process_terminal_event(
        &mut self,
        event: &InternalEvent,
        term: &mut AlacrittyTerm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            &InternalEvent::Resize(new_bounds) => {
                let new_bounds = normalize_terminal_bounds(new_bounds);
                trace!("Resizing: new_bounds={new_bounds:?}");

                self.last_content.terminal_bounds = new_bounds;

                if let TerminalType::Pty { pty_tx, .. } = &self.terminal_type {
                    pty_tx.resize(new_bounds);
                }

                resize(term, new_bounds);
                // If there are matches we need to emit a wake up event to
                // invalidate the matches and recalculate their locations
                // in the new terminal layout
                if !self.matches.is_empty() {
                    cx.emit(Event::Wakeup);
                }
            }
            InternalEvent::Clear => {
                trace!("Clearing");
                clear_saved_screen(term);
                cx.emit(Event::Wakeup);
            }
            InternalEvent::Scroll(scroll) => {
                trace!("Scrolling: scroll={scroll:?}");
                scroll_display(term, *scroll);
                self.refresh_hovered_word(window);

                if self.vi_mode_enabled {
                    update_vi_cursor_for_scroll(term, *scroll);
                    if let Some(selection_head) = update_selection_to_vi_cursor(term) {
                        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                        if let Some(selection_text) = selection_text(term) {
                            cx.write_to_primary(ClipboardItem::new_string(selection_text));
                        }

                        self.selection_head = Some(selection_head);
                        cx.emit(Event::SelectionsChanged)
                    }
                }
            }
            InternalEvent::SetSelection(selection) => {
                trace!("Setting selection: selection={selection:?}");
                set_term_selection(term, selection.as_ref());

                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                if let Some(selection_text) = selection_text(term) {
                    cx.write_to_primary(ClipboardItem::new_string(selection_text));
                }

                if let Some(selection) = selection {
                    self.selection_head = Some(selection.head);
                }
                cx.emit(Event::SelectionsChanged)
            }
            InternalEvent::UpdateSelection(position) => {
                trace!("Updating selection: position={position:?}");
                let (point, side) = grid_point_and_side(
                    *position,
                    self.last_content.terminal_bounds,
                    display_offset(term),
                );

                if update_term_selection(term, point, side) {
                    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                    if let Some(selection_text) = selection_text(term) {
                        cx.write_to_primary(ClipboardItem::new_string(selection_text));
                    }

                    self.selection_head = Some(point);
                    cx.emit(Event::SelectionsChanged)
                }
            }

            InternalEvent::Copy(keep_selection) => {
                trace!("Copying selection: keep_selection={keep_selection:?}");
                if let Some(txt) = selection_text(term) {
                    cx.write_to_clipboard(ClipboardItem::new_string(txt));
                    if !keep_selection.unwrap_or_else(|| {
                        let settings = TerminalSettings::get_global(cx);
                        settings.keep_selection_on_copy
                    }) {
                        self.events.push_back(InternalEvent::SetSelection(None));
                    }
                }
            }
            InternalEvent::ScrollToPoint(point) => {
                trace!("Scrolling to point: point={point:?}");
                scroll_to_point(term, *point);
                self.refresh_hovered_word(window);
            }
            InternalEvent::ScrollToPointAligned(point) => {
                trace!("Scrolling to aligned point: point={point:?}");
                scroll_to_point_aligned(term, *point);
                self.refresh_hovered_word(window);
            }
            InternalEvent::MoveViCursorToPoint(point) => {
                trace!("Move vi cursor to point: point={point:?}");
                vi_goto_point(term, *point);
                self.refresh_hovered_word(window);
            }
            InternalEvent::ToggleViMode => {
                trace!("Toggling vi mode");
                self.vi_mode_enabled = !self.vi_mode_enabled;
                toggle_term_vi_mode(term);
            }
            InternalEvent::ViMotion(motion) => {
                trace!("Performing vi motion: motion={motion:?}");
                vi_motion(term, *motion);
            }
            InternalEvent::FindHyperlink(position, open) => {
                trace!("Finding hyperlink at position: position={position:?}, open={open:?}");

                let point = grid_point(
                    *position,
                    self.last_content.terminal_bounds,
                    display_offset(term),
                );

                match find_from_terminal_point(
                    term,
                    point,
                    &mut self.hyperlink_regex_searches,
                    self.path_style,
                ) {
                    Some(hyperlink) => {
                        self.process_hyperlink(hyperlink, *open, cx);
                    }
                    None => {
                        self.last_content.last_hovered_word = None;
                        cx.emit(Event::NewNavigationTarget(None));
                    }
                }
            }
            InternalEvent::ProcessHyperlink(hyperlink, open) => {
                self.process_hyperlink(hyperlink.clone(), *open, cx);
            }
        }
    }

    fn process_hyperlink(&mut self, hyperlink: HyperlinkMatch, open: bool, cx: &mut Context<Self>) {
        let HyperlinkMatch {
            text: maybe_url_or_path,
            is_url,
            range,
        } = hyperlink;
        let prev_hovered_word = self.last_content.last_hovered_word.take();

        let target = self.navigate_target(&maybe_url_or_path, is_url);

        if open {
            cx.emit(Event::Open(target));
        } else {
            self.update_selected_word(prev_hovered_word, range, maybe_url_or_path, target, cx);
        }
    }

    /// Resolve a hyperlink text into a navigation target (URL or path-like).
    fn navigate_target(&self, maybe_url_or_path: &str, is_url: bool) -> MaybeNavigationTarget {
        if is_url {
            if let Some(path) = maybe_url_or_path.strip_prefix("file://") {
                let decoded_path = urlencoding::decode(path)
                    .map(|decoded| decoded.into_owned())
                    .unwrap_or_else(|_| path.to_owned());

                MaybeNavigationTarget::PathLike(PathLikeTarget {
                    maybe_path: decoded_path,
                    terminal_dir: self.working_directory(),
                })
            } else {
                MaybeNavigationTarget::Url(maybe_url_or_path.to_owned())
            }
        } else {
            MaybeNavigationTarget::PathLike(PathLikeTarget {
                maybe_path: maybe_url_or_path.to_owned(),
                terminal_dir: self.working_directory(),
            })
        }
    }

    /// Open a hyperlink identified by the link picker.
    pub fn open_link(&mut self, text: &str, is_url: bool, cx: &mut Context<Self>) {
        let target = self.navigate_target(text, is_url);
        cx.emit(Event::Open(target));
    }

    /// Collect every hyperlink visible on screen, for the link picker.
    pub fn visible_hyperlinks(&mut self) -> Vec<(String, bool)> {
        let term_lock = self.term.lock();
        find_all_visible_links(
            &term_lock,
            &mut self.hyperlink_regex_searches,
            self.path_style,
        )
    }

    /// Collect generic hints visible on screen: links, paths, hashes, UUIDs,
    /// IPs, and matches from `terminal.hints`.
    pub fn visible_hints(&self, rules: &[HintRule]) -> Vec<HintMatch> {
        let term_lock = self.term.lock();
        hints::find_visible_hints(&term_lock, rules, &self.template.path_hyperlink_regexes)
    }

    fn find_hyperlink_at_point(&mut self, point: Point) -> Option<HyperlinkMatch> {
        let term_lock = self.term.lock();
        find_from_terminal_point(
            &term_lock,
            point,
            &mut self.hyperlink_regex_searches,
            self.path_style,
        )
    }

    fn update_selected_word(
        &mut self,
        prev_word: Option<HoveredWord>,
        word_match: Range,
        word: String,
        navigation_target: MaybeNavigationTarget,
        cx: &mut Context<Self>,
    ) {
        if let Some(prev_word) = prev_word
            && prev_word.word == word
            && prev_word.word_match == word_match
        {
            self.last_content.last_hovered_word = Some(HoveredWord {
                word,
                word_match,
                id: prev_word.id,
            });
            return;
        }

        self.last_content.last_hovered_word = Some(HoveredWord {
            word,
            word_match,
            id: self.next_link_id(),
        });
        cx.emit(Event::NewNavigationTarget(Some(navigation_target)));
        cx.notify()
    }

    fn next_link_id(&mut self) -> usize {
        let res = self.next_link_id;
        self.next_link_id = self.next_link_id.wrapping_add(1);
        res
    }

    pub fn last_content(&self) -> &Content {
        &self.last_content
    }

    pub fn set_cursor_shape(&mut self, cursor_shape: SettingsCursorShape) {
        set_default_cursor_style(&mut self.term_config, cursor_shape);
        apply_config(&self.term, &self.term_config);
    }

    /// Apply text-matching settings: word separators and the vi mode cursor
    /// shape.
    pub fn apply_text_settings(&mut self, settings: &TerminalSettings) {
        set_text_options(
            &mut self.term_config,
            settings.word_separators.as_deref(),
            settings.vi_cursor_shape,
        );
        apply_config(&self.term, &self.term_config);
    }

    /// Apply graphics-related terminal settings (image display + pool budget).
    pub fn apply_graphics_settings(&mut self, settings: &TerminalSettings) {
        self.term_config.graphics_enabled = settings.image_display;
        self.term_config.max_image_memory = settings.max_image_memory;
        apply_config(&self.term, &self.term_config);
    }

    pub fn write_output(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        // Inject bytes directly into the terminal emulator and refresh the UI.
        // This bypasses the PTY/event loop for display-only terminals.
        let mut previous_byte_was_cr = false;
        let converted = convert_lf_to_crlf(bytes, &mut previous_byte_was_cr);

        let mut term = self.term.lock();
        self.output_processor.advance(&mut *term, &converted);
        drop(term);
        self.detect_init_command_startup_marker();
        // `sync` rebuilds the painted `last_content` only when the content is
        // dirty, and the PTY event loop is what normally sets that flag. Output
        // fed straight into the emulator has to mark it here, or a terminal
        // driven by the daemon (or any other display-only source) would keep
        // painting its stale snapshot until the next keystroke or resize.
        self.content_dirty = true;
        cx.emit(Event::Wakeup);
    }

    pub fn total_lines(&self) -> usize {
        total_lines(&self.term.lock_unfair())
    }

    pub fn viewport_lines(&self) -> usize {
        screen_lines(&self.term.lock_unfair())
    }

    /// Grid points where shell prompts started (OSC 133), oldest first.
    pub fn prompt_marks(&self) -> Vec<Point> {
        term_prompt_marks(&self.term.lock_unfair())
    }

    /// The most recent prompt mark, if any.
    pub fn last_prompt_mark(&self) -> Option<Point> {
        last_term_prompt_mark(&self.term.lock_unfair())
    }

    /// The command line currently being edited after the latest shell prompt.
    ///
    /// Returns `None` when shell integration has not reported an active prompt
    /// (`OSC 133;B`), so callers can safely fall back to the shell's own input
    /// handling outside of a command prompt.
    pub fn current_command_input(&self) -> Option<String> {
        current_command_input_text(&self.term.lock_unfair())
    }

    /// The visible text before the cursor on its current grid line.
    ///
    /// This is a fallback for shells that have not loaded Terry's OSC 133
    /// integration. Callers must additionally ensure a command is not running
    /// before treating the line as shell input.
    pub fn current_line_input(&self) -> Option<String> {
        current_line_input_text(&self.term.lock_unfair())
    }

    /// First visible row of the viewport, in grid coordinates.
    fn prompt_navigation_reference(&self) -> i32 {
        -(self.last_content.display_offset as i32)
    }

    /// Scroll so the previous shell prompt (OSC 133) becomes the first visible
    /// row. Returns whether the viewport moved.
    pub fn jump_to_previous_prompt(&mut self) -> bool {
        let marks = self.prompt_marks();
        let reference = self.prompt_navigation_reference();
        let Some(mark) = previous_prompt_mark(&marks, reference) else {
            return false;
        };
        self.events
            .push_back(InternalEvent::ScrollToPointAligned(mark));
        true
    }

    /// Scroll so the next shell prompt (OSC 133) becomes the first visible row.
    /// Prompts on the live screen cannot be aligned to the top, so those scroll
    /// back to the bottom instead.
    /// Returns whether the viewport moved.
    pub fn jump_to_next_prompt(&mut self) -> bool {
        let marks = self.prompt_marks();
        let reference = self.prompt_navigation_reference();
        if let Some(mark) = next_prompt_mark(&marks, reference) {
            if mark.line >= 0 {
                self.events.push_back(InternalEvent::Scroll(Scroll::Bottom));
            } else {
                self.events
                    .push_back(InternalEvent::ScrollToPointAligned(mark));
            }
            return true;
        }
        if self.last_content.display_offset > 0 {
            self.events.push_back(InternalEvent::Scroll(Scroll::Bottom));
            return true;
        }
        false
    }

    //To test:
    //- Activate match on terminal (scrolling and selection)
    //- Editor search snapping behavior

    pub fn activate_match(&mut self, index: usize) {
        if let Some(search_match) = self.matches.get(index).cloned() {
            self.set_selection(Some(Selection::simple_range(search_match)));
            if self.vi_mode_enabled {
                self.events
                    .push_back(InternalEvent::MoveViCursorToPoint(search_match.end()));
            } else {
                self.events
                    .push_back(InternalEvent::ScrollToPoint(search_match.start()));
            }
        }
    }

    pub fn select_matches(&mut self, matches: &[Range]) {
        let matches_to_select = self
            .matches
            .iter()
            .filter(|self_match| matches.contains(self_match))
            .cloned()
            .collect::<Vec<_>>();
        for match_to_select in matches_to_select {
            self.set_selection(Some(Selection::simple_range(match_to_select)));
        }
    }

    pub fn select_all(&mut self) {
        let term = self.term.lock();
        let range = full_content_range(&term);
        drop(term);
        self.set_selection(Some(Selection::simple_range(range)));
    }

    /// Select a range on the visible screen, e.g. after choosing a hint.
    pub fn select_range(&mut self, range: Range) {
        self.set_selection(Some(Selection::simple_range(range)));
    }

    fn set_selection(&mut self, selection: Option<Selection>) {
        self.events
            .push_back(InternalEvent::SetSelection(selection));
    }

    pub fn copy(&mut self, keep_selection: Option<bool>) {
        self.events.push_back(InternalEvent::Copy(keep_selection));
    }

    pub fn clear(&mut self) {
        self.events.push_back(InternalEvent::Clear)
    }

    pub fn shrink_to_used(&mut self) {
        shrink_to_used(&mut self.term.lock());
    }

    pub fn scroll_line_up(&mut self) {
        self.events
            .push_back(InternalEvent::Scroll(Scroll::Delta(1)));
    }

    pub fn scroll_up_by(&mut self, lines: usize) {
        self.events
            .push_back(InternalEvent::Scroll(Scroll::Delta(lines as i32)));
    }

    pub fn scroll_line_down(&mut self) {
        self.events
            .push_back(InternalEvent::Scroll(Scroll::Delta(-1)));
    }

    pub fn scroll_down_by(&mut self, lines: usize) {
        self.events
            .push_back(InternalEvent::Scroll(Scroll::Delta(-(lines as i32))));
    }

    pub fn scroll_page_up(&mut self) {
        self.events.push_back(InternalEvent::Scroll(Scroll::PageUp));
    }

    pub fn scroll_page_down(&mut self) {
        self.events
            .push_back(InternalEvent::Scroll(Scroll::PageDown));
    }

    pub fn scroll_to_top(&mut self) {
        self.events.push_back(InternalEvent::Scroll(Scroll::Top));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.events.push_back(InternalEvent::Scroll(Scroll::Bottom));
    }

    pub fn scrolled_to_top(&self) -> bool {
        self.last_content.scrolled_to_top
    }

    pub fn scrolled_to_bottom(&self) -> bool {
        self.last_content.scrolled_to_bottom
    }

    /// Return a GPU-ready [`gpui::RenderImage`] for a decoded terminal image,
    /// caching it so texture upload happens once per image.
    ///
    /// Animated images (GIF / kitty animation frames) produce a multi-frame
    /// [`gpui::RenderImage`] which GPUI animates automatically.
    pub fn render_image(
        &mut self,
        image: &Arc<alacritty_terminal::graphics::Image>,
    ) -> Arc<gpui::RenderImage> {
        let cache_key = (image.id, image.generation);
        if let Some(cached) = self.image_cache.get(&cache_key) {
            return cached.clone();
        }

        // GPUI expects BGRA byte order and per-frame delays.
        let mut frames = smallvec::SmallVec::<[image::Frame; 1]>::new();
        for frame in std::iter::once(image.clone()).chain(image.frames.iter().cloned()) {
            let mut bgra = frame.rgba.as_ref().clone();
            for pixel in bgra.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            let rgba_image =
                image::RgbaImage::from_raw(frame.width, frame.height, bgra).expect("valid size");
            let delay_ms = frame.delay_ms.max(1);
            let delay = image::Delay::from_numer_denom_ms(delay_ms, 1000);
            frames.push(image::Frame::from_parts(rgba_image, 0, 0, delay));
        }

        let render_image = Arc::new(gpui::RenderImage::new(frames));

        // Animated images bump `generation` every frame, which would otherwise
        // accumulate a stale cache entry per frame and eventually trigger the
        // wholesale `clear()` below, forcing *every* visible image (including
        // static ones) to be re-decoded and re-uploaded every frame. Keep only
        // the newest generation per image id instead.
        self.image_cache.retain(|&(id, _), _| id != image.id);

        // Bound the cache; evicted entries are lazily re-uploaded on demand.
        if self.image_cache.len() >= 128 {
            self.image_cache.clear();
        }
        self.image_cache.insert(cache_key, render_image.clone());
        render_image
    }

    ///Resize the terminal and the PTY.
    pub fn set_size(&mut self, new_bounds: TerminalBounds) {
        let new_bounds = normalize_terminal_bounds(new_bounds);

        // Keep the graphics engine's cell size in sync for placement sizing.
        self.term
            .lock()
            .set_image_cell_size(new_bounds.cell_width.into(), new_bounds.line_height.into());

        let old_bounds = self.last_content.terminal_bounds;
        self.last_content.terminal_bounds = new_bounds;

        // Avoid spamming PTY resizes on pixel-level size changes (e.g. while dragging edges),
        // since those can generate excessive SIGWINCH/reflows and cause visible flicker.
        let requires_resize = old_bounds.num_lines() != new_bounds.num_lines()
            || old_bounds.num_columns() != new_bounds.num_columns()
            || old_bounds.cell_width != new_bounds.cell_width
            || old_bounds.line_height != new_bounds.line_height;

        if !requires_resize {
            return;
        }

        // Terminals that mirror a session owned by another process have no PTY
        // of their own, so forward the grid size instead of relying on the
        // event loop's resize path.
        if old_bounds.num_lines() != new_bounds.num_lines()
            || old_bounds.num_columns() != new_bounds.num_columns()
        {
            self.resize_tap.emit(
                new_bounds.num_columns() as u16,
                new_bounds.num_lines() as u16,
            );
        }

        match self.events.back_mut() {
            Some(InternalEvent::Resize(pending_bounds)) => *pending_bounds = new_bounds,
            _ => self.events.push_back(InternalEvent::Resize(new_bounds)),
        }
    }

    /// Write the Input payload to the PTY, if applicable.
    /// (This is a no-op for display-only terminals.)
    fn write_to_pty(&self, input: impl Into<Cow<'static, [u8]>>) {
        let input = input.into();
        #[cfg(any(test, feature = "test-support"))]
        self.pty_write_log.borrow_mut().push(input.to_vec());
        if let TerminalType::Pty { pty_tx, .. } = &self.terminal_type {
            if log::log_enabled!(log::Level::Debug) {
                if let Ok(str) = str::from_utf8(&input) {
                    log::debug!("Writing to PTY: {:?}", str);
                } else {
                    log::debug!("Writing to PTY: {:?}", input);
                }
            }
            pty_tx.notify(input);
        }
    }

    pub fn input(&mut self, input: impl Into<Cow<'static, [u8]>>) {
        self.keyboard_input_sent = true;
        self.complete_init_command_startup_handshake();
        self.write_input(input);
    }

    /// Sends a shell-level marker command and returns a task that completes when
    /// the marker appears in terminal output. Already complete for non-PTY
    /// terminals or those whose child has exited.
    ///
    /// Call at most once per terminal: a second handshake drops the previous
    /// `Sender`, which would write the init command twice.
    pub fn start_init_command_startup_handshake(&mut self) -> Task<()> {
        if !self.is_pty() || self.child_exited.is_some() {
            return Task::ready(());
        }

        debug_assert!(
            self.init_command_startup_tx.is_none(),
            "start_init_command_startup_handshake called while a handshake is already in flight"
        );

        let (startup_tx, startup_rx) = async_channel::bounded(1);
        let startup_task = self.background_executor.spawn(async move {
            match startup_rx.recv().await {
                Ok(()) | Err(_) => {}
            }
        });

        let marker_id = NEXT_INIT_COMMAND_STARTUP_MARKER_ID.fetch_add(1, Ordering::Relaxed);
        self.init_command_startup_marker = Some(init_command_startup_marker(marker_id));
        self.init_command_startup_tx = Some(startup_tx);

        let shell_kind = self.template.shell.shell_kind(self.path_style.is_windows());
        let mut input = init_command_startup_marker_command(shell_kind, marker_id).into_bytes();
        input.push(b'\x0d');
        self.write_to_pty(input);

        startup_task
    }

    fn detect_init_command_startup_marker(&mut self) {
        let Some(marker) = self.init_command_startup_marker.as_deref() else {
            return;
        };

        let has_marker = {
            let term = self.term.lock_unfair();
            last_non_empty_lines(&term, INIT_COMMAND_STARTUP_MARKER_SEARCH_LINES)
                .iter()
                .any(|line| line.contains(marker))
        };

        if has_marker {
            self.complete_init_command_startup_handshake();
        }
    }

    fn complete_init_command_startup_handshake(&mut self) {
        self.init_command_startup_marker = None;
        if let Some(startup_tx) = self.init_command_startup_tx.take() {
            match startup_tx.try_send(()) {
                Ok(()) | Err(async_channel::TrySendError::Full(())) => {}
                Err(async_channel::TrySendError::Closed(())) => {}
            }
        }
    }

    /// Write a programmatically-generated command to the PTY as if it had been
    /// typed, without marking the terminal as having received user keyboard
    /// input.
    pub fn write_init_command(&mut self, input: impl Into<Cow<'static, [u8]>>) {
        self.write_input(input);
    }

    pub fn is_pty(&self) -> bool {
        matches!(self.terminal_type, TerminalType::Pty { .. })
    }

    pub fn write_init_command_after_startup(
        &mut self,
        input: impl Into<Cow<'static, [u8]>>,
        cx: &mut Context<Self>,
    ) -> bool {
        // Ends the handshake even if the marker was never seen (timeout
        // fallback), so detection stops scanning on every wakeup.
        self.complete_init_command_startup_handshake();

        if self.keyboard_input_sent || self.child_exited.is_some() {
            return false;
        }

        self.clear_for_init_command(cx);
        self.write_init_command(input);
        true
    }

    fn clear_for_init_command(&mut self, cx: &mut Context<Self>) {
        let mut term = self.term.lock_unfair();
        clear_saved_screen(&mut term);
        self.last_content = make_content(&mut term, &self.last_content);
        cx.emit(Event::Wakeup);
    }

    fn write_input(&mut self, input: impl Into<Cow<'static, [u8]>>) {
        self.events.push_back(InternalEvent::Scroll(Scroll::Bottom));
        self.events.push_back(InternalEvent::SetSelection(None));

        let input = input.into();
        #[cfg(any(test, feature = "test-support"))]
        self.input_log.push(input.to_vec());

        if self.input_tap.emit(&input) {
            return;
        }
        self.write_to_pty(input);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn take_input_log(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.input_log)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn take_pty_write_log(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(self.pty_write_log.get_mut())
    }

    pub fn keyboard_input_sent(&self) -> bool {
        self.keyboard_input_sent
    }

    pub fn toggle_vi_mode(&mut self) {
        self.events.push_back(InternalEvent::ToggleViMode);
    }

    pub fn vi_motion(&mut self, keystroke: &Keystroke) {
        if !self.vi_mode_enabled {
            return;
        }

        let key: Cow<'_, str> = if keystroke.modifiers.shift {
            Cow::Owned(keystroke.key.to_uppercase())
        } else {
            Cow::Borrowed(keystroke.key.as_str())
        };

        let motion: Option<ViMotion> = match key.as_ref() {
            "h" | "left" => Some(ViMotion::Left),
            "j" | "down" => Some(ViMotion::Down),
            "k" | "up" => Some(ViMotion::Up),
            "l" | "right" => Some(ViMotion::Right),
            "w" => Some(ViMotion::WordRight),
            "b" if !keystroke.modifiers.control => Some(ViMotion::WordLeft),
            "e" => Some(ViMotion::WordRightEnd),
            "%" => Some(ViMotion::Bracket),
            "$" => Some(ViMotion::Last),
            "0" => Some(ViMotion::First),
            "^" => Some(ViMotion::FirstOccupied),
            "H" => Some(ViMotion::High),
            "M" => Some(ViMotion::Middle),
            "L" => Some(ViMotion::Low),
            "{" => Some(ViMotion::ParagraphUp),
            "}" => Some(ViMotion::ParagraphDown),
            _ => None,
        };

        if let Some(motion) = motion {
            let cursor = self.last_content.cursor.point;
            let cursor_pos = GpuiPoint {
                x: cursor.column as f32 * self.last_content.terminal_bounds.cell_width,
                y: cursor.line as f32 * self.last_content.terminal_bounds.line_height,
            };
            self.events
                .push_back(InternalEvent::UpdateSelection(cursor_pos));
            self.events.push_back(InternalEvent::ViMotion(motion));
            return;
        }

        let scroll_motion = match key.as_ref() {
            "g" => Some(Scroll::Top),
            "G" => Some(Scroll::Bottom),
            "b" if keystroke.modifiers.control => Some(Scroll::PageUp),
            "f" if keystroke.modifiers.control => Some(Scroll::PageDown),
            "d" if keystroke.modifiers.control => {
                let amount = self.last_content.terminal_bounds.line_height().to_f64() as i32 / 2;
                Some(Scroll::Delta(-amount))
            }
            "u" if keystroke.modifiers.control => {
                let amount = self.last_content.terminal_bounds.line_height().to_f64() as i32 / 2;
                Some(Scroll::Delta(amount))
            }
            _ => None,
        };

        if let Some(scroll_motion) = scroll_motion {
            self.events.push_back(InternalEvent::Scroll(scroll_motion));
            return;
        }

        match key.as_ref() {
            "v" => {
                let point = self.last_content.cursor.point;
                let selection_type = SelectionType::Simple;
                let side = SelectionSide::Right;
                let selection = Selection::new(selection_type, point, side);
                self.events
                    .push_back(InternalEvent::SetSelection(Some(selection)));
            }

            "escape" => {
                self.events.push_back(InternalEvent::SetSelection(None));
            }

            "y" => {
                self.copy(Some(false));
            }

            "i" => {
                self.scroll_to_bottom();
                self.toggle_vi_mode();
            }
            _ => {}
        }
    }

    pub fn try_keystroke(&mut self, keystroke: &Keystroke, option_as_meta: bool) -> bool {
        self.try_key_event(keystroke, KeyEventType::Press, option_as_meta)
    }

    /// Sends a key event to the PTY, honoring the kitty keyboard protocol's
    /// event-type and text-reporting flags.
    pub fn try_key_event(
        &mut self,
        keystroke: &Keystroke,
        event_type: KeyEventType,
        option_as_meta: bool,
    ) -> bool {
        if self.vi_mode_enabled {
            if event_type != KeyEventType::Release {
                self.vi_motion(keystroke);
            }
            return true;
        }

        // Keep default terminal behavior
        let esc = match event_type {
            KeyEventType::Press => to_esc_str(keystroke, self.last_content.mode, option_as_meta),
            _ => to_esc_str_for_event(
                keystroke,
                self.last_content.mode,
                option_as_meta,
                event_type,
            ),
        };
        if let Some(esc) = esc {
            match esc {
                Cow::Borrowed(string) => self.input(string.as_bytes()),
                Cow::Owned(string) => self.input(string.into_bytes()),
            };
            true
        } else {
            false
        }
    }

    pub fn try_modifiers_change(
        &mut self,
        modifiers: &Modifiers,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .last_content
            .terminal_bounds
            .bounds
            .contains(&window.mouse_position())
            && modifiers.secondary()
        {
            self.refresh_hovered_word(window);
        }
        cx.notify();
    }

    ///Paste text into the terminal
    pub fn paste(&mut self, text: &str) {
        let sanitized = sanitize_paste(text);
        // Collapse CRLF and lone CR into LF before any wrapping. Programs that
        // insert bracketed paste verbatim would otherwise turn every Windows
        // line ending into two line breaks; the non-bracketed path rewrites the
        // remaining LF to CR below.
        let text = sanitized.replace("\r\n", "\n").replace('\r', "\n");
        let paste_text = if self.last_content.mode.contains(Modes::BRACKETED_PASTE) {
            format!("\x1b[200~{text}\x1b[201~")
        } else {
            text.replace('\n', "\r")
        };

        self.input(paste_text.into_bytes());
    }

    pub fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.content_dirty && self.events.is_empty() {
            return;
        }

        let term = self.term.clone();
        let mut terminal = term.lock_unfair();
        //Note that the ordering of events matters for event processing
        while let Some(e) = self.events.pop_front() {
            self.process_terminal_event(&e, &mut terminal, window, cx)
        }

        self.last_content = make_content(&mut terminal, &self.last_content);
        self.content_dirty = false;
    }

    pub fn with_renderable_cells<R>(&self, f: impl for<'a> FnOnce(RenderableCells<'a>) -> R) -> R {
        let term = self.term.lock_unfair();
        let content = term.renderable_content();
        f(RenderableCells::new(content.display_iter))
    }

    /// Snapshot of the visible screen (styled cells, cursor, size) for clients
    /// that repaint the terminal outside the app, such as the `/api/screen`
    /// IPC endpoint.
    pub fn screen_snapshot(&self) -> ScreenSnapshot {
        let term = self.term.lock_unfair();
        make_screen_snapshot(&term)
    }

    pub fn get_content(&self) -> String {
        let term = self.term.lock_unfair();
        content_text(&term)
    }

    /// Exit code of the most recently finished shell-integration command
    /// (`OSC 133;D`), if the shell reported one.
    pub fn last_exit_code(&self) -> Option<i64> {
        self.last_exit_code
    }

    /// Copy the previous command's output (tracked via `OSC 133;C/D` shell
    /// integration markers). No-op if the shell hasn't reported a finished
    /// command yet.
    pub fn copy_last_command_output(&mut self, cx: &mut Context<Self>) {
        let text = {
            let term = self.term.lock_unfair();
            last_command_output_text(&term)
        };
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.notify();
        }
    }

    /// Select the previous command's output and scroll its beginning into
    /// view. Returns whether a command range was available.
    pub fn select_last_command_output(&mut self) -> bool {
        let Some((start, end)) = ({
            let term = self.term.lock_unfair();
            last_command_output_range(&term)
        }) else {
            return false;
        };
        if start == end {
            return false;
        }
        self.events
            .push_back(InternalEvent::SetSelection(Some(Selection::simple_range(
                Range::new(start, end),
            ))));
        self.events
            .push_back(InternalEvent::ScrollToPointAligned(start));
        true
    }

    /// Re-run the previous command by writing its recorded command line to the
    /// shell. Returns whether a non-empty command was available.
    pub fn rerun_last_command(&mut self) -> bool {
        let Some(text) = ({
            let term = self.term.lock_unfair();
            last_command_input_text(&term)
        }) else {
            return false;
        };
        let mut input = text.into_bytes();
        input.push(b'\r');
        self.write_to_pty(input);
        self.events.push_back(InternalEvent::Scroll(Scroll::Bottom));
        true
    }

    /// Installs a sink that receives every chunk of raw PTY output. Used to
    /// record a session; pass `None` to stop.
    pub fn set_output_sink(&mut self, sink: Option<OutputSink>) {
        self.output_tap.set(sink);
    }

    /// Routes keyboard input here instead of the PTY. Used when the terminal
    /// mirrors a remote session.
    pub fn set_input_sink(&mut self, sink: Option<OutputSink>) {
        self.input_tap.set(sink);
    }

    /// Reports grid size changes here. Used when the terminal mirrors a session
    /// owned by another process, which needs to resize its PTY.
    pub fn set_resize_sink(&mut self, sink: Option<ResizeSink>) {
        self.resize_tap.set(sink);
    }

    pub fn last_n_non_empty_lines(&self, n: usize) -> Vec<String> {
        let terminal = self.term.lock_unfair();
        last_non_empty_lines(&terminal, n)
    }

    /// Visible grid size as `(columns, rows)`.
    pub fn grid_size(&self) -> (u16, u16) {
        let term = self.term.lock_unfair();
        (
            columns(&term).min(u16::MAX as usize) as u16,
            screen_lines(&term).min(u16::MAX as usize) as u16,
        )
    }

    /// Text of the command that most recently finished (`OSC 133`), if the
    /// shell reported shell integration markers.
    pub fn last_command_text(&self) -> Option<String> {
        let terminal = self.term.lock_unfair();
        last_command_input_text(&terminal)
    }

    /// Command line of the command currently running (`OSC 133;C`), if known.
    pub fn running_command_text(&self) -> Option<String> {
        self.term.lock_unfair().running_command_text()
    }

    /// Captured output of the command that most recently finished (`OSC 133`).
    pub fn last_command_output(&self) -> Option<String> {
        let terminal = self.term.lock_unfair();
        last_command_output_text(&terminal)
    }

    /// The mouse pointer shape requested via OSC 22, if any.
    pub fn mouse_cursor_icon(&self) -> Option<CursorIcon> {
        self.term.lock_unfair().mouse_cursor_icon()
    }

    pub fn focus_in(&self) {
        self.term.lock_unfair().is_focused = true;
        if self.last_content.mode.contains(Modes::FOCUS_IN_OUT) {
            self.write_to_pty("\x1b[I".as_bytes());
        }
    }

    pub fn focus_out(&mut self) {
        self.term.lock_unfair().is_focused = false;
        if self.last_content.mode.contains(Modes::FOCUS_IN_OUT) {
            self.write_to_pty("\x1b[O".as_bytes());
        }
    }

    fn mouse_changed(&mut self, point: Point, side: SelectionSide) -> bool {
        match self.last_mouse {
            Some((old_point, old_side)) => {
                if old_point == point && old_side == side {
                    false
                } else {
                    self.last_mouse = Some((point, side));
                    true
                }
            }
            None => {
                self.last_mouse = Some((point, side));
                true
            }
        }
    }

    pub fn mouse_mode(&self, shift: bool) -> bool {
        self.last_content.mode.intersects(Modes::MOUSE_MODE) && !shift
    }

    pub fn mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        let position = e.position - self.last_content.terminal_bounds.bounds.origin;
        // An Alt block drag suppresses the press/release it sent, so motion must
        // not be forwarded either.
        if self.mouse_mode(e.modifiers.shift) && !self.block_selection_pressed {
            // A ctrl/cmd press on a link suppressed its button-press report in
            // `mouse_down`. Since the app never saw the press, we must swallow
            // the whole gesture rather than forward later motion/release
            // reports, which would be a press-less (malformed) sequence.
            // `mouse_up` resolves it: release on the same link opens it,
            // otherwise the gesture is dropped.
            if self.mouse_down_hyperlink.is_none() {
                let (point, side) = grid_point_and_side(
                    position,
                    self.last_content.terminal_bounds,
                    self.last_content.display_offset,
                );

                if self.mouse_changed(point, side) {
                    let bytes = mouse_moved_report(
                        point,
                        e.pressed_button,
                        e.modifiers,
                        self.last_content.mode,
                    );

                    if let Some(bytes) = bytes {
                        self.write_to_pty(bytes);
                    }
                }
            }
        } else {
            self.schedule_find_hyperlink(e.modifiers, e.position);
        }
        cx.notify();
    }

    fn schedule_find_hyperlink(&mut self, modifiers: Modifiers, position: GpuiPoint<Pixels>) {
        if self.selection_phase == SelectionPhase::Selecting
            || !modifiers.secondary()
            || !self.last_content.terminal_bounds.bounds.contains(&position)
        {
            self.last_content.last_hovered_word = None;
            return;
        }

        // Throttle hyperlink searches to avoid excessive processing
        let now = Instant::now();
        if self
            .last_hyperlink_search_position
            .map_or(true, |last_pos| {
                // Only search if mouse moved significantly or enough time passed
                let distance_moved = ((position.x - last_pos.x).abs()
                    + (position.y - last_pos.y).abs())
                    > FIND_HYPERLINK_THROTTLE_PX;
                let time_elapsed = now.duration_since(self.last_mouse_move_time).as_millis() > 100;
                distance_moved || time_elapsed
            })
        {
            self.last_mouse_move_time = now;
            self.last_hyperlink_search_position = Some(position);
            self.events.push_back(InternalEvent::FindHyperlink(
                position - self.last_content.terminal_bounds.bounds.origin,
                false,
            ));
        }
    }

    pub fn select_word_at_event_position(&mut self, e: &MouseDownEvent) {
        let position = e.position - self.last_content.terminal_bounds.bounds.origin;
        let (point, side) = grid_point_and_side(
            position,
            self.last_content.terminal_bounds,
            self.last_content.display_offset,
        );
        let selection = Selection::new(SelectionType::Semantic, point, side);
        self.events
            .push_back(InternalEvent::SetSelection(Some(selection)));
    }

    pub fn mouse_drag(
        &mut self,
        e: &MouseMoveEvent,
        region: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let position = e.position - self.last_content.terminal_bounds.bounds.origin;
        // A block selection started with Alt keeps tracking the pointer even
        // while the application has mouse reporting enabled.
        if !self.mouse_mode(e.modifiers.shift) || self.block_selection_pressed {
            if let Some(hyperlink) = &self.mouse_down_hyperlink {
                let point = grid_point(
                    position,
                    self.last_content.terminal_bounds,
                    self.last_content.display_offset,
                );

                if !hyperlink.range.contains(point) {
                    self.mouse_down_hyperlink = None;
                } else {
                    return;
                }
            }

            // Ignore tiny pointer movements so that a click that jitters by a
            // pixel or two (e.g. the window-focusing click) does not begin a
            // selection. Mirrors the drag threshold used by gpui's `div`.
            if self.selection_phase != SelectionPhase::Selecting
                && let Some(mouse_down_position) = self.mouse_down_position
                && (e.position - mouse_down_position).magnitude() <= SELECTION_DRAG_THRESHOLD
            {
                return;
            }

            self.selection_phase = SelectionPhase::Selecting;
            // Alacritty has the same ordering, of first updating the selection
            // then scrolling 15ms later
            self.events
                .push_back(InternalEvent::UpdateSelection(position));

            // Doesn't make sense to scroll the alt screen
            if !self.last_content.mode.contains(Modes::ALT_SCREEN) {
                let scroll_lines = match self.drag_line_delta(e, region) {
                    Some(value) => value,
                    None => return,
                };

                self.events
                    .push_back(InternalEvent::Scroll(Scroll::Delta(scroll_lines)));
            }

            cx.notify();
        }
    }

    fn drag_line_delta(&self, e: &MouseMoveEvent, region: Bounds<Pixels>) -> Option<i32> {
        let top = region.origin.y;
        let bottom = region.bottom_left().y;

        let scroll_lines = if e.position.y < top {
            let scroll_delta = (top - e.position.y).pow(1.1);
            (scroll_delta / self.last_content.terminal_bounds.line_height).ceil() as i32
        } else if e.position.y > bottom {
            let scroll_delta = -((e.position.y - bottom).pow(1.1));
            (scroll_delta / self.last_content.terminal_bounds.line_height).floor() as i32
        } else {
            return None;
        };

        Some(scroll_lines.clamp(-3, 3))
    }

    pub fn mouse_down(&mut self, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let position = e.position - self.last_content.terminal_bounds.bounds.origin;
        let point = grid_point(
            position,
            self.last_content.terminal_bounds,
            self.last_content.display_offset,
        );
        // Reset here as well as on release, so a lost mouse-up cannot leave the
        // flag suppressing mouse reporting for later gestures.
        self.block_selection_pressed = false;

        if e.button == MouseButton::Left
            && e.modifiers.secondary()
            && (TerminalSettings::get_global(cx).open_links_in_mouse_mode
                || !self.mouse_mode(e.modifiers.shift))
        {
            self.mouse_down_hyperlink = self.find_hyperlink_at_point(point);

            if self.mouse_down_hyperlink.is_some() {
                return;
            }
        }

        if self.mouse_mode(e.modifiers.shift) {
            let bytes =
                mouse_button_report(point, e.button, e.modifiers, true, self.last_content.mode);

            if let Some(bytes) = bytes {
                self.write_to_pty(bytes);
            }
        } else {
            match e.button {
                MouseButton::Left => {
                    self.mouse_down_position = Some(e.position);
                    let (point, side) = grid_point_and_side(
                        position,
                        self.last_content.terminal_bounds,
                        self.last_content.display_offset,
                    );

                    // Alt-drag selects a rectangular block, matching iTerm2 and
                    // VS Code. It takes precedence over application mouse
                    // reporting so it works in full-screen programs too.
                    if e.modifiers.alt && e.click_count >= 1 {
                        self.block_selection_pressed = true;
                        self.events
                            .push_back(InternalEvent::SetSelection(Some(Selection::new(
                                SelectionType::Block,
                                point,
                                side,
                            ))));
                        return;
                    }

                    if e.click_count == 1 && e.modifiers.shift {
                        if self.last_content.selection.is_some() {
                            // Shift+click extends the existing selection to this point.
                            self.events
                                .push_back(InternalEvent::UpdateSelection(position));
                        } else {
                            // With no selection yet, Shift is the escape hatch for
                            // selecting text while an app has mouse tracking enabled,
                            // so anchor a selection here for the drag to extend.
                            self.events.push_back(InternalEvent::SetSelection(Some(
                                Selection::new(SelectionType::Simple, point, side),
                            )));
                        }
                        return;
                    }

                    let selection = match e.click_count {
                        0 => return, //This is a release
                        1 => Some(Selection::new(SelectionType::Simple, point, side)),
                        2 => {
                            // Smart selection rules refine what a double-click
                            // selects; without a match this is a word selection.
                            let rules = TerminalSettings::get_global(cx).smart_selection.clone();
                            let smart = if rules.is_empty() {
                                None
                            } else {
                                let term = self.term.lock();
                                smart_selection_range(&term, point, &rules)
                            };

                            match smart {
                                Some((range, SmartSelectionAction::Copy)) => {
                                    self.events.push_back(InternalEvent::SetSelection(Some(
                                        Selection::simple_range(range),
                                    )));
                                    self.events.push_back(InternalEvent::Copy(Some(true)));
                                    return;
                                }
                                Some((range, SmartSelectionAction::Select)) => {
                                    Some(Selection::simple_range(range))
                                }
                                None => Some(Selection::new(SelectionType::Semantic, point, side)),
                            }
                        }
                        3 => Some(Selection::new(SelectionType::Lines, point, side)),
                        _ => None,
                    };

                    if let Some(selection) = selection {
                        self.events
                            .push_back(InternalEvent::SetSelection(Some(selection)));
                    }
                }
                MouseButton::Middle => {
                    // Middle-clicking inside the current selection copies it to
                    // the clipboard; clicking elsewhere pastes the clipboard,
                    // matching kitty's default middle-click behavior.
                    let clicked_on_selection = self
                        .last_content
                        .selection
                        .as_ref()
                        .map(|selection| selection.contains(point))
                        .unwrap_or(false);

                    if clicked_on_selection {
                        self.copy(Some(true));
                    } else if let Some(item) = cx.read_from_clipboard() {
                        let text = item.text().unwrap_or_default();
                        self.paste(&text);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn mouse_up(&mut self, e: &MouseUpEvent, cx: &Context<Self>) {
        let setting = TerminalSettings::get_global(cx);
        // Clear the block-drag flag on every path so a suppressed press never
        // leaks into the next gesture.
        let block_selection_pressed = std::mem::take(&mut self.block_selection_pressed);

        let position = e.position - self.last_content.terminal_bounds.bounds.origin;
        if let Some(mouse_down_hyperlink) = self.mouse_down_hyperlink.take() {
            let point = grid_point(
                position,
                self.last_content.terminal_bounds,
                self.last_content.display_offset,
            );

            if self
                .find_hyperlink_at_point(point)
                .is_some_and(|mouse_up_hyperlink| mouse_up_hyperlink == mouse_down_hyperlink)
            {
                self.events
                    .push_back(InternalEvent::ProcessHyperlink(mouse_down_hyperlink, true));
                self.selection_phase = SelectionPhase::Ended;
                self.last_mouse = None;
                self.mouse_down_position = None;
                return;
            }

            if self.mouse_mode(e.modifiers.shift) {
                self.selection_phase = SelectionPhase::Ended;
                self.last_mouse = None;
                self.mouse_down_position = None;
                return;
            }
        }

        if self.mouse_mode(e.modifiers.shift) && !block_selection_pressed {
            let point = grid_point(
                position,
                self.last_content.terminal_bounds,
                self.last_content.display_offset,
            );

            let bytes =
                mouse_button_report(point, e.button, e.modifiers, false, self.last_content.mode);

            if let Some(bytes) = bytes {
                self.write_to_pty(bytes);
            }
        } else {
            if e.button == MouseButton::Left && setting.copy_on_select {
                self.copy(Some(true));
            }

            //Hyperlinks
            if self.selection_phase == SelectionPhase::Ended {
                let mouse_cell_index =
                    content_index_for_mouse(position, &self.last_content.terminal_bounds);
                if let Some(link) = self
                    .last_content
                    .cells
                    .get(mouse_cell_index)
                    .and_then(|cell| cell.hyperlink())
                {
                    cx.open_url(link.uri());
                } else if e.modifiers.secondary() {
                    self.events
                        .push_back(InternalEvent::FindHyperlink(position, true));
                }
            }
        }

        self.selection_phase = SelectionPhase::Ended;
        self.last_mouse = None;
        self.mouse_down_position = None;
    }

    ///Scroll the terminal
    pub fn scroll_wheel(&mut self, e: &ScrollWheelEvent, scroll_multiplier: f32) {
        let mouse_mode = self.mouse_mode(e.shift);
        // Only forward wheel events to the program while it is running on the
        // alternate screen (fullscreen TUIs like vim/htop/less handle them). On
        // the primary screen, programs (daemons, shells) usually don't
        // understand mouse wheel sequences; forwarding would make scrolling
        // appear broken and echo garbage into the terminal.
        let forward_mouse = mouse_mode && self.last_content.mode.contains(Modes::ALT_SCREEN);
        let scroll_multiplier = if forward_mouse { 1. } else { scroll_multiplier };

        if let Some(scroll_lines) = self.determine_scroll_lines(e, scroll_multiplier)
            && scroll_lines != 0
        {
            if forward_mouse {
                let point = grid_point(
                    e.position - self.last_content.terminal_bounds.bounds.origin,
                    self.last_content.terminal_bounds,
                    self.last_content.display_offset,
                );

                if let Some(scrolls) = scroll_report(point, scroll_lines, e, self.last_content.mode)
                {
                    for scroll in scrolls {
                        self.write_to_pty(scroll);
                    }
                };
            } else if self
                .last_content
                .mode
                .contains(Modes::ALT_SCREEN | Modes::ALTERNATE_SCROLL)
                && !e.shift
            {
                self.write_to_pty(alt_scroll(scroll_lines));
            } else {
                self.events
                    .push_back(InternalEvent::Scroll(Scroll::Delta(scroll_lines)));
            }
        }
    }

    fn refresh_hovered_word(&mut self, window: &Window) {
        self.schedule_find_hyperlink(window.modifiers(), window.mouse_position());
    }

    fn determine_scroll_lines(
        &mut self,
        e: &ScrollWheelEvent,
        scroll_multiplier: f32,
    ) -> Option<i32> {
        let line_height = self.last_content.terminal_bounds.line_height;
        match e.touch_phase {
            /* Reset scroll state on started */
            TouchPhase::Started => {
                self.scroll_px = px(0.);
                None
            }
            /* Calculate the appropriate scroll lines */
            TouchPhase::Moved => {
                let old_offset = (self.scroll_px / line_height) as i32;

                self.scroll_px += e.delta.pixel_delta(line_height).y * scroll_multiplier;

                let new_offset = (self.scroll_px / line_height) as i32;

                // Whenever we hit the edges, reset our stored scroll to 0
                // so we can respond to changes in direction quickly
                self.scroll_px %= self.last_content.terminal_bounds.height();

                Some(new_offset - old_offset)
            }
            // Cancellation does not commit a scroll, same as a plain end.
            TouchPhase::Ended | TouchPhase::Cancelled => None,
        }
    }

    pub fn find_matches(&self, searcher: Search, cx: &Context<Self>) -> Task<Vec<Range>> {
        let term = self.term.clone();
        cx.background_spawn(async move {
            let term = term.lock();
            search_matches(&term, searcher)
        })
    }

    pub fn shell(&self) -> &task::Shell {
        &self.template.shell
    }
    pub fn working_directory(&self) -> Option<PathBuf> {
        if self.is_remote_terminal {
            // The remote shell's directory can't be inspected locally; use the
            // directory it reports via `OSC 7` (if any).
            self.osc7_cwd.clone()
        } else {
            // Display-only terminals (daemon-backed sessions, tmux mirrors)
            // have no local process to inspect, so fall back to the directory
            // the shell reported via `OSC 7`.
            self.client_side_working_directory()
                .or_else(|| self.osc7_cwd.clone())
        }
    }

    /// The directory to *show* for this terminal: the remote shell's directory
    /// while an SSH connection is active, otherwise the local one.
    ///
    /// Kept separate from [`Terminal::working_directory`], which stays local on
    /// purpose: it feeds process spawning and session persistence, where a
    /// remote path would point at a directory that does not exist here.
    pub fn display_working_directory(&self) -> Option<PathBuf> {
        self.remote_working_directory()
            .or_else(|| self.working_directory())
    }

    /// Seeds the working directory before the shell reports one via `OSC 7`,
    /// e.g. the directory a daemon-backed session was spawned in.
    ///
    /// Ignored once the shell has reported a directory of its own.
    pub fn set_initial_working_directory(&mut self, cwd: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.osc7_cwd.is_none()
            && let Some(cwd) = cwd.filter(|cwd| !cwd.as_os_str().is_empty())
        {
            self.osc7_cwd = Some(cwd);
            cx.emit(Event::CwdChanged);
        }
    }

    /// Whether the process attached to this terminal has exited.
    pub fn has_exited(&self) -> bool {
        self.child_exited.is_some() || self.reported_exit_code.is_some()
    }

    /// Records an exit reported by a session host (the terminal daemon).
    ///
    /// The child process belongs to the daemon, so this emulator never receives
    /// an `ExitStatus` of its own; the reported code is the authoritative one.
    ///
    /// Runs the parts of the local PTY exit path that still apply here, so a
    /// daemon-backed terminal behaves the same way: modes the exited program
    /// left enabled are reset, any init-command handshake ends, and typing
    /// `exit`/Ctrl+D closes the tab instead of leaving a dead terminal behind.
    pub fn mark_exited(&mut self, code: i32, cx: &mut Context<Self>) {
        if self.has_exited() {
            return;
        }
        self.reported_exit_code = Some(code);
        self.last_exit_code = Some(code as i64);
        self.term.lock().reset_modes();
        self.complete_init_command_startup_handshake();
        // The daemon reports `128 + signal` when the shell was killed, so only a
        // zero code counts as a clean exit here.
        self.close_after_interactive_exit(code == 0, cx);
    }

    /// Force-refreshes the foreground process cwd. Prefer this when spawning a
    /// sibling terminal that should inherit the live shell directory.
    pub fn latest_working_directory(&self) -> Option<PathBuf> {
        if self.is_remote_terminal {
            return None;
        }
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => info.latest_cwd(),
            // No process to inspect: the last directory the shell reported is
            // the freshest one available.
            TerminalType::DisplayOnly => self.osc7_cwd.clone(),
        }
    }

    /// Normalizes the command name of the foreground process, if one is known.
    pub fn foreground_process_command_name(&self) -> Option<String> {
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => info
                .current
                .read()
                .as_ref()
                .and_then(|process| foreground_process_command_from_argv(&process.argv)),
            TerminalType::DisplayOnly => None,
        }
    }

    /// Full argv of the foreground process, if one is known.
    pub fn foreground_process_argv(&self) -> Option<Vec<String>> {
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => info
                .current
                .read()
                .as_ref()
                .map(|process| process.argv.clone()),
            TerminalType::DisplayOnly => None,
        }
    }

    /// The SSH session the focused terminal is running, if any.
    ///
    /// The connection runs *inside* the local shell, so the local side still
    /// sees a local shell. A local PTY reports the `ssh` foreground process; for
    /// daemon-backed terminals, whose processes live outside this process, the
    /// command the terminal was spawned with and the remote directory its shell
    /// reports over `OSC 7` identify the connection instead.
    pub fn ssh_session(&self) -> Option<SshSession> {
        if self.has_exited() {
            return None;
        }
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => {
                let current = info.current.read();
                if let Some(destination) = current
                    .as_ref()
                    .and_then(|process| ssh_destination_from_argv(&process.argv))
                {
                    return Some(SshSession { destination });
                }

                // The process snapshot is refreshed asynchronously. During the
                // hand-off from the shell to `ssh` it can still name the shell,
                // which used to re-enable local path completion for a remote
                // session. The command marker is a safe fallback: treating a
                // local line as remote only disables Terry's completion,
                // whereas the reverse reads the wrong filesystem.
                self.ssh_destination_from_command_context()
                    .map(|destination| SshSession { destination })
            }
            TerminalType::DisplayOnly => {
                // No process to inspect. The destination recorded at spawn time
                // keeps the marker until the shell reports that it is local
                // again, and a remote `OSC 7` report both proves the connection
                // is up and names the remote host. A local `ssh` command is the
                // remaining signal: remote shell integration may be unavailable,
                // or the remote hostname may match this machine.
                if self.local_osc7_after_remote {
                    return None;
                }
                self.ssh_destination_from_command_context()
                    .or_else(|| self.remote_osc7_host())
                    .or_else(|| self.ssh_destination.clone())
                    .map(|destination| SshSession { destination })
            }
        }
    }

    fn ssh_destination_from_command_context(&self) -> Option<String> {
        if self.local_osc7_after_remote {
            return None;
        }
        self.ssh_command_hint
            .as_ref()
            .map(|hint| hint.destination.clone())
    }

    /// Whether this terminal is attached to a filesystem other than the local
    /// one, so operations such as path completion must not inspect it locally.
    pub fn is_remote_session(&self) -> bool {
        self.is_remote_terminal
            || self.ssh_session().is_some()
            || (!self.local_osc7_after_remote && self.remote_osc7_host().is_some())
    }

    /// Records the destination of an SSH connection this terminal was launched
    /// with.
    ///
    /// Needed for daemon-backed terminals: their processes belong to the session
    /// host, so the GUI cannot inspect the foreground process to notice `ssh`.
    /// The value is dropped again once the remote session reports that it is
    /// back at a local prompt.
    pub fn set_ssh_destination(&mut self, destination: Option<String>) {
        self.ssh_destination = destination
            .map(|destination| destination.trim().to_string())
            .filter(|destination| !destination.is_empty());
        self.remote_osc7_seen = false;
        self.local_osc7_after_remote = false;
    }

    /// The directory the *remote* shell reported over `OSC 7`.
    ///
    /// Only meaningful while [`Terminal::ssh_session`] is active: before the
    /// connection is established (and after it returns to the local prompt)
    /// `OSC 7` describes the local shell's directory instead. The report also
    /// has to come from another host, otherwise an SSH login whose remote shell
    /// happens to have the same name as this machine would be taken for a local
    /// one.
    pub fn remote_working_directory(&self) -> Option<PathBuf> {
        self.ssh_session()?;
        // A launch-time destination without a remote report yet has no remote
        // directory to show.
        self.remote_osc7_host()?;
        if self.local_osc7_after_remote {
            return None;
        }
        self.osc7_cwd
            .clone()
            .filter(|cwd| !cwd.as_os_str().is_empty())
    }

    /// Host of the last `OSC 7` report when it came from another machine.
    ///
    /// Shell integration reports `file://$HOSTNAME/...`. A host that is neither
    /// this machine nor a loopback alias means the report came from a remote
    /// shell (SSH) rather than the local one.
    fn remote_osc7_host(&self) -> Option<String> {
        let host = self.osc7_host.as_deref()?;
        (!is_local_hostname(host)).then(|| host.to_string())
    }

    /// Script path passed to a `node`/`bun`/`deno` foreground process, if any.
    ///
    /// npm-installed CLIs run as `node .../node_modules/<package>/dist/cli.js`,
    /// so their process name is the runtime rather than the tool itself. Callers
    /// use this path to recognise such tools.
    pub fn foreground_process_script_path(&self) -> Option<String> {
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => info
                .current
                .read()
                .as_ref()
                .and_then(|process| foreground_process_script_from_argv(&process.argv)),
            TerminalType::DisplayOnly => None,
        }
    }

    /// Whether closing the terminal would terminate a foreground command or a
    /// running task. An idle shell counts as "not running": closing it is the
    /// normal way to close a tab.
    pub fn is_running_command(&self) -> bool {
        if self.has_exited() {
            return false;
        }
        if self
            .task
            .as_ref()
            .is_some_and(|task| task.status == TaskStatus::Running)
        {
            return true;
        }
        let TerminalType::Pty { info, .. } = &self.terminal_type else {
            return false;
        };
        let current = info.current.read();
        let Some(process) = current.as_ref() else {
            return false;
        };
        let Some(command) = foreground_process_command_from_argv(&process.argv) else {
            return false;
        };
        !is_shell_command_name(&command)
    }

    /// Returns the working directory of the process that's connected to the PTY.
    /// That means it returns the working directory of the local shell or program
    /// that's running inside the terminal.
    ///
    /// This does *not* return the working directory of the shell that runs on the
    /// remote host, in case Zed is connected to a remote host.
    fn client_side_working_directory(&self) -> Option<PathBuf> {
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => info
                .current
                .read()
                .as_ref()
                .map(|process| process.cwd.clone())
                .filter(|cwd| !cwd.as_os_str().is_empty()),
            TerminalType::DisplayOnly => None,
        }
    }

    pub fn title(&self, truncate: bool) -> String {
        const MAX_CHARS: usize = 25;
        match &self.task {
            Some(task_state) => {
                if truncate {
                    truncate_and_trailoff(&task_state.spawned_task.label, MAX_CHARS)
                } else {
                    task_state.spawned_task.full_label.clone()
                }
            }
            None => self
                .title_override
                .as_ref()
                .map(|title_override| title_override.to_string())
                .unwrap_or_else(|| match &self.terminal_type {
                    // Computed before taking the process lock: the display
                    // directory reads the same process info.
                    TerminalType::Pty { info, .. } => {
                        let display_cwd = self.display_working_directory();
                        info.current
                            .read()
                            .as_ref()
                            .map(|fpi| {
                                // An SSH terminal shows the remote directory it
                                // is in, not the local one the client sits in.
                                let process_file = display_cwd
                                    .clone()
                                    .unwrap_or_else(|| fpi.cwd.clone())
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_default();

                                let argv = fpi.argv.as_slice();
                                let process_name = format!(
                                    "{}{}",
                                    fpi.name,
                                    if !argv.is_empty() {
                                        format!(" {}", (argv[1..]).join(" "))
                                    } else {
                                        "".to_string()
                                    }
                                );
                                let (process_file, process_name) = if truncate {
                                    (
                                        truncate_and_trailoff(&process_file, MAX_CHARS),
                                        truncate_and_trailoff(&process_name, MAX_CHARS),
                                    )
                                } else {
                                    (process_file, process_name)
                                };
                                format!("{process_file} — {process_name}")
                            })
                            .unwrap_or_else(|| "Terminal".to_string())
                    }
                    TerminalType::DisplayOnly => self
                        .osc7_cwd
                        .as_ref()
                        .and_then(|cwd| cwd.file_name())
                        .map(|name| name.to_string_lossy().into_owned())
                        .filter(|name| !name.is_empty())
                        .map(|name| {
                            if truncate {
                                truncate_and_trailoff(&name, MAX_CHARS)
                            } else {
                                name
                            }
                        })
                        .unwrap_or_else(|| "Terminal".to_string()),
                }),
        }
    }

    pub fn kill_active_task(&mut self) {
        if let Some(task) = self.task()
            && task.status == TaskStatus::Running
        {
            match &self.terminal_type {
                TerminalType::Pty { info, .. } => {
                    // First kill the foreground process group (the command running in the shell)
                    info.kill_current_process();
                    // Then kill the shell itself so that the terminal exits properly
                    // and wait_for_completed_task can complete
                    info.kill_child_process();
                }
                TerminalType::DisplayOnly => {
                    // Non-PTY task terminals own their subprocess directly.
                    if let Some(subprocess) = &self.subprocess {
                        subprocess.kill();
                    }
                }
            }
        }
    }

    pub fn pid(&self) -> Option<sysinfo::Pid> {
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => info.pid(),
            TerminalType::DisplayOnly => None,
        }
    }

    pub fn pid_getter(&self) -> Option<&ProcessIdGetter> {
        match &self.terminal_type {
            TerminalType::Pty { info, .. } => Some(info.pid_getter()),
            TerminalType::DisplayOnly => None,
        }
    }

    pub fn task(&self) -> Option<&TaskState> {
        self.task.as_ref()
    }

    pub fn wait_for_completed_task(&self, cx: &App) -> Task<Option<ExitStatus>> {
        if let Some(task) = self.task() {
            if task.status == TaskStatus::Running {
                let completion_receiver = task.completion_rx.clone();
                return cx.spawn(async move |_| completion_receiver.recv().await.ok().flatten());
            } else if let Ok(status) = task.completion_rx.try_recv() {
                return Task::ready(status);
            }
        }
        Task::ready(None)
    }

    fn register_task_finished(
        &mut self,
        exit_status: Option<ExitStatus>,
        cx: &mut Context<Terminal>,
    ) {
        // Reset terminal modes that the exited program may have left enabled
        // (mouse reporting, alternate screen, scroll region, ...). A killed or
        // crashed daemon that never restored the terminal would otherwise leave
        // it in a state where scrolling writes escape sequences to the PTY,
        // which get echoed back as garbage.
        self.term.lock().reset_modes();
        if let Some(tx) = &self.completion_tx {
            tx.try_send(exit_status).ok();
        }
        if let Some(e) = exit_status {
            self.child_exited = Some(e);
        }
        self.complete_init_command_startup_handshake();
        let Some(task) = &mut self.task else {
            // For interactive shells (no task), we need to differentiate:
            // 1. User-initiated exits (typed "exit", Ctrl+D, etc.) - always close,
            //    even if the shell exits with a non-zero code (e.g. after `false`).
            // 2. Shell spawn failures (bad $SHELL) - don't close, so the user sees
            //    the error. Spawn failures never receive keyboard input.
            let clean_exit = self.child_exited.is_none_or(|e| e.code() == Some(0));
            self.close_after_interactive_exit(clean_exit, cx);
            return;
        };
        if task.status != TaskStatus::Running {
            return;
        }
        match exit_status.and_then(|e| e.code()) {
            Some(error_code) => {
                task.status.register_task_exit(error_code);
            }
            None => {
                task.status.register_terminal_exit();
            }
        };

        let (finished_successfully, task_line, command_line) = task_summary(task, exit_status);
        let mut lines_to_show = Vec::new();
        if task.spawned_task.show_summary {
            lines_to_show.push(task_line.as_str());
        }
        if task.spawned_task.show_command {
            lines_to_show.push(command_line.as_str());
        }
        let hide = task.spawned_task.hide;

        if !lines_to_show.is_empty() {
            // SAFETY: the invocation happens on non `TaskStatus::Running` tasks, once,
            // after either `AlacTermEvent::Exit` or `AlacTermEvent::ChildExit` events that are spawned
            // when Zed task finishes and no more output is made.
            // After the task summary is output once, no more text is appended to the terminal.
            unsafe { append_text_to_term(&mut self.term.lock(), &lines_to_show) };
        }

        match hide {
            HideStrategy::Never => {}
            HideStrategy::Always => {
                cx.emit(Event::CloseTerminal);
            }
            HideStrategy::OnSuccess => {
                if finished_successfully {
                    cx.emit(Event::CloseTerminal);
                }
            }
        }
    }

    /// Closes the tab for an interactive shell that has exited, unless the
    /// shell never received keyboard input and died abnormally (a shell that
    /// failed to start), in which case staying open keeps the error visible.
    ///
    /// `clean_exit` is false for a non-zero code and for death by signal.
    fn close_after_interactive_exit(&mut self, clean_exit: bool, cx: &mut Context<Self>) {
        if self.keyboard_input_sent || clean_exit {
            cx.emit(Event::CloseTerminal);
        }
    }

    pub fn vi_mode_enabled(&self) -> bool {
        self.vi_mode_enabled
    }

    pub fn clone_builder(&self, cx: &App, cwd: Option<PathBuf>) -> Task<Result<TerminalBuilder>> {
        self.clone_builder_with_env(cx, cwd, &HashMap::default())
    }

    /// Like [`Self::clone_builder`], but lets the caller override environment
    /// variables. Used to give a cloned terminal its own
    /// `TERRY_TERMINAL_TOKEN` instead of inheriting the source terminal's.
    pub fn clone_builder_with_env(
        &self,
        cx: &App,
        cwd: Option<PathBuf>,
        env_overrides: &HashMap<String, String>,
    ) -> Task<Result<TerminalBuilder>> {
        // Prefer an explicitly supplied cwd (often a freshly refreshed path)
        // over the cached title-update value, which can be stale or empty.
        let working_directory = cwd.or_else(|| self.working_directory());
        let mut env = self.template.env.clone();
        for (key, value) in env_overrides {
            env.insert(key.clone(), value.clone());
        }
        TerminalBuilder::new(
            working_directory,
            None,
            self.template.shell.clone(),
            env,
            self.template.cursor_shape,
            self.template.alternate_scroll,
            self.template.max_scroll_history_lines,
            self.template.path_hyperlink_regexes.clone(),
            self.template.path_hyperlink_timeout_ms,
            self.is_remote_terminal,
            self.template.window_id,
            None,
            cx,
            self.activation_script.clone(),
            self.path_style,
        )
    }
}

const TASK_DELIMITER: &str = "⏵ ";
fn task_summary(task: &TaskState, exit_status: Option<ExitStatus>) -> (bool, String, String) {
    let escaped_full_label = task
        .spawned_task
        .full_label
        .replace("\r\n", "\r")
        .replace('\n', "\r");
    let task_label = |suffix: &str| format!("{TASK_DELIMITER}Task `{escaped_full_label}` {suffix}");
    let (success, task_line) = match exit_status {
        Some(status) => {
            let code = status.code();
            #[cfg(unix)]
            let signal = status.signal();
            #[cfg(not(unix))]
            let signal: Option<i32> = None;

            match (code, signal) {
                (Some(0), _) => (true, task_label("finished successfully")),
                (Some(code), _) => (
                    false,
                    task_label(&format!("finished with exit code: {code}")),
                ),
                (None, Some(signal)) => (
                    false,
                    task_label(&format!("terminated by signal: {signal}")),
                ),
                (None, None) => (false, task_label("finished")),
            }
        }
        None => (false, task_label("finished")),
    };
    let escaped_command_label = task
        .spawned_task
        .command_label
        .replace("\r\n", "\r")
        .replace('\n', "\r");
    let command_line = format!("{TASK_DELIMITER}Command: {escaped_command_label}");
    (success, task_line, command_line)
}

/// Converts bare LFs into CRLFs so output captured from a pipe (rather than a
/// PTY) wraps correctly in Alacritty. A PTY's line discipline performs this
/// `ONLCR` translation for us; piped output (e.g. `ls` run outside a PTY) only
/// emits `\n`, which moves Alacritty's cursor down without returning it to
/// column zero and makes the rendered output look misaligned. Alacritty has no
/// setting for this, so we insert a `\r` before each `\n` that lacks one.
fn convert_lf_to_crlf(bytes: &[u8], previous_byte_was_cr: &mut bool) -> Vec<u8> {
    let mut converted = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        if byte == b'\n' && !*previous_byte_was_cr {
            converted.push(b'\r');
        }
        converted.push(byte);
        *previous_byte_was_cr = byte == b'\r';
    }
    converted
}

/// Owns a non-PTY task subprocess and the background task pumping its output
/// into the terminal emulator. Used by headless hosts (e.g. the eval CLI) where
/// PTY allocation fails with `ENOTTY`. Dropping this kills the child.
struct SubprocessHandle {
    child: Arc<parking_lot::Mutex<Option<util::process::Child>>>,
    _reader: Task<()>,
}

impl SubprocessHandle {
    fn kill(&self) {
        if let Some(child) = self.child.lock().as_mut() {
            child.kill().log_err();
        }
    }
}

/// Spawns `program`/`args` as a plain subprocess with piped stdout/stderr and
/// drives its output into `term`, mirroring what the Alacritty event loop does
/// for a PTY but without one. Used when [`HeadlessTerminal`] is enabled.
fn spawn_task_subprocess(
    program: String,
    args: Vec<String>,
    env: HashMap<String, String>,
    working_directory: Option<PathBuf>,
    term: Arc<AlacrittyTermLock>,
    events_tx: async_channel::Sender<PtyEvent>,
    executor: &BackgroundExecutor,
) -> Result<SubprocessHandle> {
    use futures::io::AsyncReadExt as _;
    use std::process::Stdio;

    let mut command = util::command::new_std_command(&program);
    command.args(&args);
    command.envs(&env);
    if let Some(directory) = &working_directory {
        command.current_dir(directory);
    }

    let mut child =
        util::process::Child::spawn(command, Stdio::null(), Stdio::piped(), Stdio::piped())?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let child = Arc::new(parking_lot::Mutex::new(Some(child)));

    let reader = executor.spawn({
        let child = child.clone();
        let executor = executor.clone();
        async move {
            // stdout and stderr are pumped concurrently, each through its own
            // parser; the shared term mutex serializes grid mutation.
            type BoxedReader = Box<dyn futures::io::AsyncRead + Unpin + Send>;
            let pump = |reader: Option<BoxedReader>| {
                let term = term.clone();
                let events_tx = events_tx.clone();
                async move {
                    let Some(mut reader) = reader else { return };
                    let mut processor = Processor::<StdSyncHandler>::new();
                    let mut buffer = [0u8; 8192];
                    let mut previous_byte_was_cr = false;
                    loop {
                        match reader.read(&mut buffer).await {
                            Ok(0) => return,
                            Err(error) => {
                                log::warn!("failed to read subprocess output: {error}");
                                return;
                            }
                            Ok(count) => {
                                let converted =
                                    convert_lf_to_crlf(&buffer[..count], &mut previous_byte_was_cr);
                                {
                                    let mut term = term.lock();
                                    processor.advance(&mut *term, &converted);
                                }
                                events_tx
                                    .try_send(PtyEvent::Event(TerminalBackendEvent::Wakeup))
                                    .ok();
                            }
                        }
                    }
                }
            };
            let stdout = stdout.map(|reader| Box::new(reader) as BoxedReader);
            let stderr = stderr.map(|reader| Box::new(reader) as BoxedReader);
            futures::future::join(pump(stdout), pump(stderr)).await;

            // Both pipes are closed, so the child has exited or is about to.
            // Poll for its status without holding the lock across an await.
            let status = loop {
                let status = match child.lock().as_mut() {
                    Some(child) => match child.try_status() {
                        Ok(status) => status,
                        Err(error) => {
                            log::warn!("failed to get subprocess exit status: {error}");
                            break None;
                        }
                    },
                    None => Some(ExitStatus::default()),
                };
                match status {
                    Some(status) => break Some(status),
                    None => executor.timer(Duration::from_millis(20)).await,
                }
            };
            child.lock().take();
            let event = match status {
                Some(status) => TerminalBackendEvent::ChildExit(status),
                None => TerminalBackendEvent::Exit,
            };
            events_tx.try_send(PtyEvent::Event(event)).ok();
        }
    });

    Ok(SubprocessHandle {
        child,
        _reader: reader,
    })
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(subprocess) = self.subprocess.take() {
            subprocess.kill();
        }
        if let TerminalType::Pty { pty_tx, info } =
            std::mem::replace(&mut self.terminal_type, TerminalType::DisplayOnly)
        {
            pty_tx.shutdown();
            info.terminate_child_process();

            let timer = self.background_executor.timer(Duration::from_millis(100));
            self.background_executor
                .spawn(async move {
                    timer.await;
                    info.kill_child_process();
                })
                .detach();
        }
    }
}

impl EventEmitter<Event> for Terminal {}

/// Greatest prompt mark strictly above `reference`, i.e. the prompt before the
/// current viewport or cursor.
fn previous_prompt_mark(marks: &[Point], reference: i32) -> Option<Point> {
    marks
        .iter()
        .rev()
        .copied()
        .find(|mark| mark.line < reference)
}

/// Smallest prompt mark strictly below `reference`, i.e. the prompt after the
/// current viewport or cursor.
fn next_prompt_mark(marks: &[Point], reference: i32) -> Option<Point> {
    marks.iter().copied().find(|mark| mark.line > reference)
}

/// Strip control characters from pasted text so clipboard contents cannot
/// inject terminal escape sequences (OSC 52, title changes, cursor movement)
/// or keyboard shortcuts such as Ctrl-C. Tabs and line breaks are preserved.
fn sanitize_paste(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\r' | '\t'))
        .collect()
}

fn normalize_path_command_name(command: &str) -> Option<String> {
    const MAX_COMMAND_NAME_LENGTH: usize = 64;

    let command = command.trim();
    if command.is_empty() || command.starts_with('.') || command.starts_with('-') {
        return None;
    }

    // `argv[0]` is frequently an absolute path: a launcher script `exec`s the
    // real binary by path (`/home/me/.local/share/pi-node/current/bin/node`), and
    // the kernel keeps that spelling. Reduce it to the basename so the command
    // is recognisable at all; the caller only ever compares it against bare
    // names such as `node`.
    let command = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .trim();

    if command.is_empty() || command.len() > MAX_COMMAND_NAME_LENGTH {
        return None;
    }

    let mut command = command.to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1"] {
        if command.ends_with(suffix) {
            command.truncate(command.len() - suffix.len());
            break;
        }
    }

    if command.is_empty()
        || !command.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return None;
    }

    Some(command)
}

fn foreground_process_command_from_argv(argv: &[String]) -> Option<String> {
    let command = argv
        .first()
        .and_then(|command| normalize_path_command_name(command));

    if !matches!(
        command.as_deref(),
        Some("node" | "python" | "python3" | "bun" | "deno")
    ) {
        return command;
    }

    argv.iter()
        .skip(1)
        .filter_map(|argument| normalize_script_command_name(argument))
        .next()
        .or(command)
}

/// An SSH connection opened from a terminal.
///
/// The destination is what the status bar shows (`alice@web`), i.e. the host
/// argument of the local `ssh` process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshSession {
    /// `[user@]host` the connection points at, as typed on the command line.
    pub destination: String,
}

#[derive(Clone, Debug)]
struct SshCommandHint {
    destination: String,
    /// Command nesting depth at which the local `ssh` command started.
    depth: usize,
}

impl SshSession {
    /// The SSH session an argv starts, e.g. `["ssh", "-t", "web"]`.
    ///
    /// Terminal owners call this for the command they spawn, so a session that
    /// lives behind a session host (where the foreground process is not visible)
    /// is still recognised.
    pub fn from_argv(argv: &[String]) -> Option<Self> {
        ssh_destination_from_argv(argv).map(|destination| Self { destination })
    }
}

/// Destination of an SSH argv (`ssh [-options] destination [command...]`).
///
/// Returns `None` when the process is not `ssh`, so callers can pass any
/// foreground argv without checking the command name first.
fn ssh_destination_from_argv(argv: &[String]) -> Option<String> {
    let command = argv.first()?;
    let base = command_basename(command);
    if !base.eq_ignore_ascii_case("ssh") {
        return None;
    }
    ssh_destination(argv)
}

fn ssh_destination_from_command_text(command: &str, shell_kind: ShellKind) -> Option<String> {
    let argv = shell_kind.split(command).unwrap_or_else(|| {
        command
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>()
    });
    let mut index = 0;

    while index < argv.len() {
        let argument = &argv[index];
        if is_env_assignment(argument) {
            index += 1;
            continue;
        }

        let base = command_basename(argument);
        if base.eq_ignore_ascii_case("ssh") {
            return ssh_destination(&argv[index..]);
        }
        if matches!(base, "command" | "builtin" | "exec" | "nohup" | "time") {
            index += 1;
            while let Some(option) = argv.get(index) {
                if !option.starts_with('-') {
                    break;
                }
                let takes_separate_value = base == "exec" && option == "-a";
                index += 1;
                if takes_separate_value {
                    index += 1;
                }
            }
            continue;
        }
        if base == "sudo" {
            index += 1;
            while let Some(option) = argv.get(index) {
                if !option.starts_with('-') || option == "-" {
                    break;
                }
                let takes_separate_value = matches!(
                    option.as_str(),
                    "-u" | "-g" | "-p" | "-C" | "-D" | "-R" | "-T" | "-U" | "-r" | "-t" | "-c"
                );
                index += 1;
                if takes_separate_value
                    && argv.get(index).is_some_and(|value| !value.starts_with('-'))
                {
                    index += 1;
                }
            }
            continue;
        }
        if base == "env" {
            index += 1;
            while let Some(argument) = argv.get(index) {
                if argument.starts_with('-') {
                    let takes_separate_value = matches!(argument.as_str(), "-u" | "-C" | "-S");
                    index += 1;
                    if takes_separate_value {
                        index += 1;
                    }
                } else if is_env_assignment(argument) {
                    index += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        return None;
    }

    None
}

fn command_basename(command: &str) -> &str {
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    base.strip_suffix(".exe").unwrap_or(base)
}

fn is_env_assignment(argument: &str) -> bool {
    let Some((name, _)) = argument.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name
            .chars()
            .all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// Finds the destination argument in an OpenSSH argv, skipping options and
/// their values so `ssh -p 2222 alice@example.com` reports the host rather
/// than `2222`.
fn ssh_destination(argv: &[String]) -> Option<String> {
    let mut args = argv.iter().skip(1);
    while let Some(argument) = args.next() {
        if argument == "--" {
            return args.next().filter(|value| !value.is_empty()).cloned();
        }
        if !argument.starts_with('-') || argument == "-" {
            return (!argument.is_empty()).then(|| argument.clone());
        }
        if argument.starts_with("--") {
            continue;
        }

        let options = &argument[1..];
        let takes_separate_value =
            options.chars().any(ssh_option_takes_argument) && options.chars().count() == 1;
        if takes_separate_value {
            args.next();
        }
    }
    None
}

fn ssh_option_takes_argument(option: char) -> bool {
    matches!(
        option,
        'B' | 'b'
            | 'c'
            | 'D'
            | 'E'
            | 'e'
            | 'F'
            | 'I'
            | 'i'
            | 'J'
            | 'L'
            | 'l'
            | 'm'
            | 'O'
            | 'o'
            | 'p'
            | 'Q'
            | 'R'
            | 'S'
            | 'W'
            | 'w'
    )
}

/// Whether `host` names this machine, so an `OSC 7` report from it describes a
/// local directory.
fn is_local_hostname(host: &str) -> bool {
    let host = host.trim();
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
    {
        return true;
    }

    static LOCAL: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let local = LOCAL.get_or_init(|| {
        let mut names = Vec::new();
        if let Some(name) = sysinfo::System::host_name() {
            names.push(name.to_lowercase());
        }
        names
    });
    let host = host.to_lowercase();
    if local.iter().any(|name| *name == host) {
        return true;
    }
    // `host.example.com` is this machine when only the short name is known.
    local
        .iter()
        .any(|name| host.split('.').next() == Some(name.as_str()))
}

/// Returns the script argument of a JavaScript/TypeScript runtime, e.g.
/// `.../node_modules/@earendil-works/pi-coding-agent/dist/cli.js`.
fn foreground_process_script_from_argv(argv: &[String]) -> Option<String> {
    let command = argv
        .first()
        .and_then(|command| normalize_path_command_name(command))?;

    if !matches!(command.as_str(), "node" | "bun" | "deno") {
        return None;
    }

    argv.iter()
        .skip(1)
        .find(|argument| !argument.starts_with('-'))
        .cloned()
}

/// Command names that mean "the shell is sitting at a prompt". Everything else
/// (ssh, vim, less, a coding agent, …) is treated as a running command worth
/// confirming before the tab is closed.
fn is_shell_command_name(command: &str) -> bool {
    matches!(
        command,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "mksh"
            | "tcsh"
            | "csh"
            | "nu"
            | "nushell"
            | "pwsh"
            | "powershell"
            | "cmd"
            | "xonsh"
            | "elvish"
            | "rc"
            | "login"
            | "conhost"
            | "openconsole"
    )
}

fn normalize_script_command_name(argument: &str) -> Option<String> {
    let path = Path::new(argument);
    let stem = path
        .file_stem()
        .and_then(|file_stem| file_stem.to_str())
        .and_then(normalize_path_command_name);

    // Inside an npm package a generic entry point (`dist/cli.js`,
    // `dist/bundle/cli.js`, `dist/main.mjs`) says nothing about the tool, so the
    // package name is the better answer.
    if stem.as_deref().is_none_or(is_generic_entry_point) {
        if let Some(package) = package_directory_of(path) {
            return normalize_path_command_name(&package);
        }
    }

    // Otherwise a script is identified by its own name, e.g.
    // `scripts/customer-data-export.js`.
    stem
}

/// The npm package a script inside `node_modules/` belongs to.
///
/// Returns `None` for anything outside a `node_modules` tree, so a project's own
/// `scripts/index.js` is not mistaken for a package.
///
/// Entry points sit one or two directories below the package root
/// (`dist/cli.js`, `dist/bundle/cli.js`, `bin/codex.js`), so walk up until the
/// `node_modules` segment is found rather than guessing a fixed depth. The npm
/// scope (`@openai/codex`) is part of the directory name but is not what a
/// caller matches against executable names, so it is dropped.
fn package_directory_of(path: &Path) -> Option<String> {
    let mut current = path.parent()?;
    loop {
        let name = current.file_name()?.to_str()?;
        // The package root is the directory directly under `node_modules/`, or
        // under a scope directory (`node_modules/@openai/codex`).
        let parent = current.parent().and_then(|parent| parent.file_name());
        let under_node_modules = parent.is_some_and(|parent| parent == "node_modules");
        let under_scope = parent.is_some_and(|parent| parent.to_str().is_some_and(|parent| {
            parent.starts_with('@')
                && current
                    .parent()
                    .and_then(|scope| scope.parent())
                    .and_then(|above| above.file_name())
                    .is_some_and(|above| above == "node_modules")
        }));
        if under_node_modules || under_scope {
            return Some(name.strip_suffix("-cli").unwrap_or(name).to_string());
        }
        if !is_runtime_directory(name) {
            return None;
        }
        current = current.parent()?;
    }
}

/// Directories that sit between an npm package root and its entry point.
fn is_runtime_directory(name: &str) -> bool {
    matches!(
        name,
        "dist" | "bundle" | "bin" | "build" | "lib" | "src" | "esm" | "cjs"
    )
}

/// Entry-point file stems that identify the packaging, not the tool.
fn is_generic_entry_point(stem: &str) -> bool {
    matches!(
        stem,
        "index" | "cli" | "main" | "bin" | "bundle" | "entry" | "app" | "start" | "run"
    )
}

fn content_index_for_mouse(pos: GpuiPoint<Pixels>, terminal_bounds: &TerminalBounds) -> usize {
    let col = (pos.x / terminal_bounds.cell_width()).round() as usize;
    let clamped_col = min(col, terminal_bounds.num_columns().saturating_sub(1));
    let row = (pos.y / terminal_bounds.line_height()).round() as usize;
    let clamped_row = min(row, terminal_bounds.num_lines().saturating_sub(1));
    clamped_row * terminal_bounds.num_columns() + clamped_col
}

/// Converts an 8 bit ANSI color to its GPUI equivalent.
/// Accepts `usize` for compatibility with the `alacritty::Colors` interface,
/// Other than that use case, should only be called with values in the `[0,255]` range
pub fn get_color_at_index(index: usize, theme: &Theme) -> Hsla {
    let colors = theme.colors();

    match index {
        // 0-15 are the same as the named colors above
        0 => colors.terminal_ansi_black,
        1 => colors.terminal_ansi_red,
        2 => colors.terminal_ansi_green,
        3 => colors.terminal_ansi_yellow,
        4 => colors.terminal_ansi_blue,
        5 => colors.terminal_ansi_magenta,
        6 => colors.terminal_ansi_cyan,
        7 => colors.terminal_ansi_white,
        8 => colors.terminal_ansi_bright_black,
        9 => colors.terminal_ansi_bright_red,
        10 => colors.terminal_ansi_bright_green,
        11 => colors.terminal_ansi_bright_yellow,
        12 => colors.terminal_ansi_bright_blue,
        13 => colors.terminal_ansi_bright_magenta,
        14 => colors.terminal_ansi_bright_cyan,
        15 => colors.terminal_ansi_bright_white,
        // 16-231 are a 6x6x6 RGB color cube, mapped to 0-255 using steps defined by XTerm.
        // See: https://github.com/xterm-x11/xterm-snapshots/blob/master/256colres.pl
        16..=231 => {
            let (r, g, b) = rgb_for_index(index as u8);
            rgba_color(
                if r == 0 { 0 } else { r * 40 + 55 },
                if g == 0 { 0 } else { g * 40 + 55 },
                if b == 0 { 0 } else { b * 40 + 55 },
            )
        }
        // 232-255 are a 24-step grayscale ramp from (8, 8, 8) to (238, 238, 238).
        232..=255 => {
            let i = index as u8 - 232; // Align index to 0..24
            let value = i * 10 + 8;
            rgba_color(value, value, value)
        }
        // For compatibility with the alacritty::Colors interface
        // See: https://github.com/alacritty/alacritty/blob/master/alacritty_terminal/src/term/color.rs
        256 => colors.terminal_foreground,
        257 => colors.terminal_background,
        258 => theme.players().local().cursor,
        259 => colors.terminal_ansi_dim_black,
        260 => colors.terminal_ansi_dim_red,
        261 => colors.terminal_ansi_dim_green,
        262 => colors.terminal_ansi_dim_yellow,
        263 => colors.terminal_ansi_dim_blue,
        264 => colors.terminal_ansi_dim_magenta,
        265 => colors.terminal_ansi_dim_cyan,
        266 => colors.terminal_ansi_dim_white,
        267 => colors.terminal_bright_foreground,
        268 => colors.terminal_ansi_black, // 'Dim Background', non-standard color

        _ => black(),
    }
}

/// Generates the RGB channels in [0, 5] for a given index into the 6x6x6 ANSI color cube.
///
/// See: [8 bit ANSI color](https://en.wikipedia.org/wiki/ANSI_escape_code#8-bit).
///
/// Wikipedia gives a formula for calculating the index for a given color:
///
/// ```text
/// index = 16 + 36 × r + 6 × g + b (0 ≤ r, g, b ≤ 5)
/// ```
///
/// This function does the reverse, calculating the `r`, `g`, and `b` components from a given index.
fn rgb_for_index(i: u8) -> (u8, u8, u8) {
    debug_assert!((16..=231).contains(&i));
    let i = i - 16;
    let r = (i - (i % 36)) / 36;
    let g = ((i % 36) - (i % 6)) / 6;
    let b = (i % 36) % 6;
    (r, g, b)
}

pub fn rgba_color(r: u8, g: u8, b: u8) -> Hsla {
    Rgba {
        r: (r as f32 / 255.),
        g: (g as f32 / 255.),
        b: (b as f32 / 255.),
        a: 1.,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        Cell, Content, IndexedCell, TerminalBounds, TerminalBuilder, content_index_for_mouse,
        rgb_for_index,
    };
    use async_channel::Receiver;
    use collections::HashMap;
    use gpui::MouseMoveEvent;
    use gpui::{
        ClipboardItem, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels,
        TestAppContext, VisualContext, bounds, point, size,
    };
    use parking_lot::Mutex;
    use rand::{Rng, distr, rngs::StdRng};
    use regex::Regex;
    use task::{Shell, ShellBuilder};
    use terminal_settings::{HintRule, SmartSelectionRule};

    #[test]
    fn prompt_navigation_picks_adjacent_marks() {
        let marks = vec![Point::new(-30, 0), Point::new(-20, 0), Point::new(-10, 0)];

        assert_eq!(previous_prompt_mark(&marks, 0), Some(Point::new(-10, 0)));
        assert_eq!(previous_prompt_mark(&marks, -10), Some(Point::new(-20, 0)));
        assert_eq!(previous_prompt_mark(&marks, -30), None);
        assert_eq!(next_prompt_mark(&marks, -20), Some(Point::new(-10, 0)));
        assert_eq!(next_prompt_mark(&marks, -10), None);
    }

    #[test]
    fn prompt_navigation_handles_marks_inside_viewport() {
        let marks = vec![Point::new(-20, 0), Point::new(2, 0), Point::new(8, 0)];

        assert_eq!(previous_prompt_mark(&marks, 8), Some(Point::new(2, 0)));
        assert_eq!(next_prompt_mark(&marks, 2), Some(Point::new(8, 0)));
    }

    #[gpui::test]
    async fn current_command_input_tracks_prompt_lifecycle(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07ls src/te", cx);
            assert_eq!(
                terminal.current_command_input(),
                Some("ls src/te".to_string())
            );

            let columns = terminal.last_content.terminal_bounds.num_columns();
            let right_prompt = " git:(main)";
            let right_prompt_column = columns.saturating_sub(right_prompt.len());
            terminal.write_output(
                format!(
                    "\x1b7\x1b[1;{}H{}\x1b8",
                    right_prompt_column + 1,
                    right_prompt
                )
                .as_bytes(),
                cx,
            );
            assert_eq!(
                terminal.current_command_input(),
                Some("ls src/te".to_string()),
                "a zsh RPROMPT must not look like text after the cursor"
            );

            // Rewrite the line with the cursor one cell before the existing
            // trailing character.
            terminal.write_output(b"\rls src/t", cx);
            assert_eq!(
                terminal.current_command_input(),
                None,
                "completion must not append text while the cursor is inside the command"
            );
            terminal.write_output(b"e", cx);

            terminal.write_output(b"\x1b]133;C\x07", cx);
            assert_eq!(terminal.current_command_input(), None);
        });
    }

    #[gpui::test]
    async fn current_line_input_falls_back_without_prompt_marks(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"user@host:~$ ls src/te", cx);
            let columns = terminal.last_content.terminal_bounds.num_columns();
            let right_prompt = " git:(main)";
            let right_prompt_column = columns.saturating_sub(right_prompt.len());
            terminal.write_output(
                format!(
                    "\x1b7\x1b[1;{}H{}\x1b8",
                    right_prompt_column + 1,
                    right_prompt
                )
                .as_bytes(),
                cx,
            );
            assert_eq!(terminal.current_command_input(), None);
            assert_eq!(
                terminal.current_line_input(),
                Some("user@host:~$ ls src/te".to_string()),
                "the fallback must ignore a zsh RPROMPT"
            );
        });
    }

    #[test]
    fn test_init_command_startup_marker_commands_do_not_contain_marker() {
        let marker_id = 42;
        let marker = init_command_startup_marker(marker_id);

        for shell_kind in [
            ShellKind::Posix,
            ShellKind::Csh,
            ShellKind::Tcsh,
            ShellKind::Rc,
            ShellKind::Fish,
            ShellKind::PowerShell,
            ShellKind::Pwsh,
            ShellKind::Nushell,
            ShellKind::Cmd,
            ShellKind::Xonsh,
            ShellKind::Elvish,
        ] {
            let command = init_command_startup_marker_command(shell_kind, marker_id);
            assert!(
                !command.contains(&marker),
                "startup marker command for {shell_kind:?} should not contain the full marker, got {command:?}"
            );
        }
    }

    #[gpui::test]
    async fn test_init_command_startup_marker_ignores_echoed_command(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let marker_id = 4242;
        let marker = init_command_startup_marker(marker_id);
        let command = init_command_startup_marker_command(ShellKind::Posix, marker_id);
        let (startup_tx, startup_rx) = async_channel::bounded(1);

        terminal.update(cx, |terminal, cx| {
            terminal.init_command_startup_marker = Some(marker.clone());
            terminal.init_command_startup_tx = Some(startup_tx);
            terminal.write_output(command.as_bytes(), cx);
        });
        assert!(matches!(
            startup_rx.try_recv(),
            Err(async_channel::TryRecvError::Empty)
        ));

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(marker.as_bytes(), cx);
        });
        assert!(startup_rx.try_recv().is_ok());
    }

    #[test]
    fn test_normalize_path_command_name() {
        assert_eq!(normalize_path_command_name("claude"), Some("claude".into()));
        assert_eq!(normalize_path_command_name("Cargo"), Some("cargo".into()));
        assert_eq!(normalize_path_command_name("node.exe"), Some("node".into()));
        assert_eq!(
            normalize_path_command_name("my-agent_cli.1"),
            Some("my-agent_cli.1".into())
        );
        // `argv[0]` is often a path: a launcher `exec`s the real binary by
        // absolute path, so reducing it to the basename is what makes the
        // command recognisable. Relative paths stay rejected: `./local-agent`
        // names a file in the cwd, not a tool on PATH.
        assert_eq!(
            normalize_path_command_name("/usr/local/bin/cargo"),
            Some("cargo".into())
        );
        assert_eq!(
            normalize_path_command_name("target\\debug\\agent.exe"),
            Some("agent".into())
        );
        assert_eq!(normalize_path_command_name("./local-agent"), None);
        assert_eq!(normalize_path_command_name("../local-agent"), None);
        assert_eq!(normalize_path_command_name("/usr/local/bin/"), None);
        assert_eq!(normalize_path_command_name(".hidden-agent"), None);
        assert_eq!(normalize_path_command_name("agent with spaces"), None);
        assert_eq!(normalize_path_command_name("zsh"), Some("zsh".into()));
        assert_eq!(normalize_path_command_name("-zsh"), None);
        assert_eq!(normalize_path_command_name("pwsh.exe"), Some("pwsh".into()));
    }

    #[test]
    fn shell_command_names_are_not_running_commands() {
        for shell in ["zsh", "bash", "fish", "pwsh", "cmd", "login", "conhost"] {
            assert!(is_shell_command_name(shell), "{shell} is an idle shell");
        }
        for command in ["vim", "ssh", "less", "claude", "cargo"] {
            assert!(
                !is_shell_command_name(command),
                "{command} should require close confirmation"
            );
        }
    }

    #[test]
    fn paste_strips_control_characters_but_keeps_line_breaks() {
        assert_eq!(
            sanitize_paste("a\x1b]52;c;cGF5bG9hZA==\x07b\x03"),
            "a]52;c;cGF5bG9hZA==b"
        );
        assert_eq!(sanitize_paste("one\ntwo\tthree\r\n"), "one\ntwo\tthree\r\n");
    }

    #[test]
    fn test_foreground_process_command_from_interpreter_wrapper() {
        assert_eq!(
            foreground_process_command_from_argv(&[
                "node".to_string(),
                "/opt/homebrew/lib/node_modules/@google/gemini-cli/dist/index.js".to_string(),
            ]),
            Some("gemini".to_string())
        );
        assert_eq!(
            foreground_process_command_from_argv(&[
                "python3".to_string(),
                "/Users/me/.local/bin/codex.py".to_string(),
            ]),
            Some("codex".to_string())
        );
        assert_eq!(
            foreground_process_command_from_argv(&[
                "node".to_string(),
                "/Users/me/private-project/scripts/customer-data-export.js".to_string(),
            ]),
            Some("customer-data-export".to_string())
        );
    }

    /// npm packages ship generic entry points (`dist/cli.js`,
    /// `dist/bundle/cli.js`, `dist/main.mjs`). Resolving those to their file
    /// stem identifies the packaging rather than the tool, which left agents
    /// installed this way unrecognisable.
    #[test]
    fn test_foreground_process_command_from_generic_entry_points() {
        let cases = [
            (
                "/home/me/.pi/agent/install/releases/1.4.0/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js",
                "pi-coding-agent",
            ),
            (
                "/opt/homebrew/lib/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js",
                "pi-coding-agent",
            ),
            (
                "/usr/lib/node_modules/@moonshot-ai/kimi-code/dist/main.mjs",
                "kimi-code",
            ),
            (
                "/usr/lib/node_modules/@qwen-code/qwen-code/dist/index.js",
                "qwen-code",
            ),
        ];
        for (script, expected) in cases {
            assert_eq!(
                foreground_process_command_from_argv(&[
                    "node".to_string(),
                    script.to_string()
                ]),
                Some(expected.to_string()),
                "{script}"
            );
        }

        // A distinctive entry point still wins over the package directory.
        assert_eq!(
            foreground_process_command_from_argv(&[
                "node".to_string(),
                "/usr/local/lib/node_modules/@openai/codex/bin/codex.js".to_string(),
            ]),
            Some("codex".to_string())
        );
    }

    /// Only a path inside `node_modules/` belongs to a package: a project's own
    /// `scripts/index.js` is identified by its own name, not by its directory.
    #[test]
    fn test_foreground_process_command_outside_node_modules() {
        assert_eq!(
            foreground_process_command_from_argv(&[
                "node".to_string(),
                "/Users/me/private-project/scripts/customer-data-export.js".to_string(),
            ]),
            Some("customer-data-export".to_string())
        );
        assert_eq!(
            foreground_process_command_from_argv(&[
                "node".to_string(),
                "/Users/me/private-project/scripts/index.js".to_string(),
            ]),
            Some("index".to_string()),
            "a project script must not borrow its directory as a name"
        );
        assert_eq!(
            foreground_process_command_from_argv(&[
                "node".to_string(),
                "/opt/my-tool/dist/cli.js".to_string(),
            ]),
            Some("cli".to_string()),
            "without node_modules there is no package to name"
        );
    }

    /// A launcher script `exec`s the real binary by absolute path, and the
    /// kernel keeps that spelling in `argv[0]`. Rejecting anything containing a
    /// slash hid every agent started through such a wrapper.
    #[test]
    fn test_foreground_process_command_from_absolute_argv0() {
        assert_eq!(
            normalize_path_command_name("/home/me/.local/share/pi-node/current/bin/node"),
            Some("node".to_string())
        );
        assert_eq!(
            normalize_path_command_name("/usr/local/bin/claude"),
            Some("claude".to_string())
        );
        // Windows spellings, including the `.exe` suffix and `\` separators.
        assert_eq!(
            normalize_path_command_name(r"C:\Tools\node.exe"),
            Some("node".to_string())
        );
        // An absolute wrapper path still resolves through the interpreter rule.
        assert_eq!(
            foreground_process_command_from_argv(&[
                "/home/me/.local/share/pi-node/current/bin/node".to_string(),
                "/home/me/.pi/agent/install/1.4.0/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"
                    .to_string(),
            ]),
            Some("pi-coding-agent".to_string())
        );
    }

    #[cfg(not(target_os = "windows"))]
    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
    }

    /// Helper to build a test terminal running a shell command.
    /// Returns the terminal entity and a receiver for the completion signal.
    async fn build_test_terminal(
        cx: &mut TestAppContext,
        command: &str,
        args: &[&str],
    ) -> (Entity<Terminal>, Receiver<Option<ExitStatus>>) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (program, args) =
            ShellBuilder::new(&Shell::System, false).build(Some(command.to_owned()), &args);
        build_test_terminal_with_arguments(cx, program, args).await
    }

    async fn build_test_terminal_with_arguments(
        cx: &mut TestAppContext,
        program: String,
        args: Vec<String>,
    ) -> (Entity<Terminal>, Receiver<Option<ExitStatus>>) {
        let (completion_tx, completion_rx) = async_channel::unbounded();
        let builder = cx
            .update(|cx| {
                TerminalBuilder::new(
                    None,
                    None,
                    task::Shell::WithArguments {
                        program,
                        args,
                        title_override: None,
                    },
                    HashMap::default(),
                    SettingsCursorShape::default(),
                    AlternateScroll::On,
                    None,
                    vec![],
                    0,
                    false,
                    0,
                    Some(completion_tx),
                    cx,
                    vec![],
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));
        (terminal, completion_rx)
    }

    /// Builds a non-PTY (`no_pty`) task terminal, exercising the path used by
    /// headless hosts (e.g. the eval CLI) where PTY allocation fails with
    /// `ENOTTY`. The command runs as a plain subprocess whose piped output is
    /// pumped into the emulator.
    #[cfg(not(target_os = "windows"))]
    async fn build_test_subprocess_terminal(
        cx: &mut TestAppContext,
        program: String,
        args: Vec<String>,
    ) -> (Entity<Terminal>, Receiver<Option<ExitStatus>>) {
        let (completion_tx, completion_rx) = async_channel::unbounded();
        let task_state = TaskState {
            status: TaskStatus::Running,
            completion_rx: completion_rx.clone(),
            spawned_task: SpawnInTerminal {
                command: Some(program.clone()),
                args: args.clone(),
                ..Default::default()
            },
        };
        let builder = cx
            .update(|cx| {
                cx.set_global(HeadlessTerminal(true));
                TerminalBuilder::new(
                    None,
                    Some(task_state),
                    task::Shell::WithArguments {
                        program,
                        args,
                        title_override: None,
                    },
                    HashMap::default(),
                    SettingsCursorShape::default(),
                    AlternateScroll::On,
                    None,
                    vec![],
                    0,
                    false,
                    0,
                    Some(completion_tx),
                    cx,
                    vec![],
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));
        (terminal, completion_rx)
    }

    #[test]
    fn test_convert_lf_to_crlf_preserves_split_crlf() {
        let mut previous_byte_was_cr = false;
        assert_eq!(
            convert_lf_to_crlf(b"one\n", &mut previous_byte_was_cr),
            b"one\r\n"
        );
        assert!(!previous_byte_was_cr);

        let mut previous_byte_was_cr = false;
        assert_eq!(
            convert_lf_to_crlf(b"two\r", &mut previous_byte_was_cr),
            b"two\r"
        );
        assert!(previous_byte_was_cr);
        assert_eq!(
            convert_lf_to_crlf(b"\nthree", &mut previous_byte_was_cr),
            b"\nthree"
        );
        assert!(!previous_byte_was_cr);
    }

    /// Regression test for the agent terminal failing with `Not a tty (os error
    /// 25)` in headless/eval sandboxes: a `no_pty` task terminal must run
    /// without a PTY, capture stdout, and report its exit status.
    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    async fn test_no_pty_task_terminal_captures_output(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (program, args) = ShellBuilder::new(&Shell::System, false)
            .non_interactive()
            .build(Some("echo hello-from-subprocess".to_owned()), &[]);
        let (terminal, completion_rx) = build_test_subprocess_terminal(cx, program, args).await;

        assert!(
            !terminal.update(cx, |term, _| term.is_pty()),
            "no_pty terminal should not be PTY-backed"
        );
        assert_eq!(
            completion_rx.recv().await.unwrap(),
            Some(ExitStatus::default())
        );
        assert_content_eventually(&terminal, "hello-from-subprocess", cx).await;
    }

    fn init_ctrl_click_hyperlink_test(cx: &mut TestAppContext, output: &[u8]) -> Entity<Terminal> {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(output, cx);
        });

        cx.run_until_parked();

        terminal.update(cx, |terminal, _cx| {
            let mut term_lock = terminal.term.lock();
            terminal.last_content = make_content(&mut term_lock, &terminal.last_content);
            drop(term_lock);

            let terminal_bounds = TerminalBounds::new(
                px(20.0),
                px(10.0),
                bounds(point(px(0.0), px(0.0)), size(px(400.0), px(400.0))),
            );
            terminal.last_content.terminal_bounds = terminal_bounds;
            terminal.events.clear();
            terminal.take_pty_write_log();
        });

        terminal
    }

    fn ctrl_mouse_down_at(
        terminal: &mut Terminal,
        position: GpuiPoint<Pixels>,
        cx: &mut Context<Terminal>,
    ) {
        let mouse_down = MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::secondary_key(),
            click_count: 1,
            first_mouse: true,
        };
        terminal.mouse_down(&mouse_down, cx);
    }

    fn ctrl_mouse_move_to(
        terminal: &mut Terminal,
        position: GpuiPoint<Pixels>,
        cx: &mut Context<Terminal>,
    ) {
        let terminal_bounds = terminal.last_content.terminal_bounds.bounds;
        let drag_event = MouseMoveEvent {
            position,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::secondary_key(),
        };
        terminal.mouse_drag(&drag_event, terminal_bounds, cx);
    }

    fn ctrl_mouse_up_at(
        terminal: &mut Terminal,
        position: GpuiPoint<Pixels>,
        cx: &mut Context<Terminal>,
    ) {
        let mouse_up = MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::secondary_key(),
            click_count: 1,
        };
        terminal.mouse_up(&mouse_up, cx);
    }

    fn left_mouse_down_at(
        terminal: &mut Terminal,
        position: GpuiPoint<Pixels>,
        cx: &mut Context<Terminal>,
    ) {
        let mouse_down = MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: true,
        };
        terminal.mouse_down(&mouse_down, cx);
    }

    fn left_mouse_up_at(
        terminal: &mut Terminal,
        position: GpuiPoint<Pixels>,
        cx: &mut Context<Terminal>,
    ) {
        let mouse_up = MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count: 1,
        };
        terminal.mouse_up(&mouse_up, cx);
    }

    fn left_mouse_drag_to(
        terminal: &mut Terminal,
        position: GpuiPoint<Pixels>,
        cx: &mut Context<Terminal>,
    ) {
        let region = terminal.last_content.terminal_bounds.bounds;
        let drag_event = MouseMoveEvent {
            position,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::none(),
        };
        terminal.mouse_drag(&drag_event, region, cx);
    }

    fn middle_mouse_down_at(
        terminal: &mut Terminal,
        position: GpuiPoint<Pixels>,
        cx: &mut Context<Terminal>,
    ) {
        let mouse_down = MouseDownEvent {
            button: MouseButton::Middle,
            position,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: true,
        };
        terminal.mouse_down(&mouse_down, cx);
    }

    fn init_middle_click_test(
        cx: &mut TestAppContext,
    ) -> (Entity<Terminal>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let window = cx.add_empty_window();
        let terminal = window.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        // Render "hello world" on a fixed 20x10px cell grid.
        window.update_window_entity(&terminal, |terminal, window, cx| {
            terminal.write_output(b"hello world\r\n", cx);
            terminal.sync(window, cx);

            let terminal_bounds = TerminalBounds::new(
                px(10.0),
                px(20.0),
                bounds(point(px(0.0), px(0.0)), size(px(400.0), px(400.0))),
            );
            terminal.last_content.terminal_bounds = terminal_bounds;
            let mut term = terminal.term.lock_unfair();
            terminal.last_content = make_content(&mut term, &terminal.last_content);
        });

        (terminal, window)
    }

    #[gpui::test]
    async fn test_burst_output_keeps_viewport_at_bottom(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let window = cx.add_empty_window();
        let terminal = window.new(|cx| {
            TerminalBuilder::new_display_only_with_bounds(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
                // 40-line viewport (400px / 10px line height).
                TerminalBounds::new(
                    px(10.0),
                    px(10.0),
                    bounds(point(px(0.0), px(0.0)), size(px(400.0), px(400.0))),
                ),
            )
            .subscribe(cx)
        });

        // A burst of output taller than the viewport must keep following the
        // live tail. Scrolling back to the start of the burst makes long
        // commands and restored sessions appear to jump away from the prompt.
        window.update_window_entity(&terminal, |terminal, window, cx| {
            let output: Vec<u8> = (0..100)
                .flat_map(|i| format!("commit {i}\r\n").into_bytes())
                .collect();
            terminal.write_output(&output, cx);
            terminal.sync(window, cx);

            assert_eq!(
                terminal.last_content.display_offset, 0,
                "viewport should follow the end of the burst",
            );
            assert!(
                terminal.last_content.scrolled_to_bottom,
                "viewport should remain pinned to the bottom",
            );
        });

        // A small incremental write keeps following the bottom as usual.
        window.update_window_entity(&terminal, |terminal, window, cx| {
            terminal.write_output(b"prompt $ \r\n", cx);
            terminal.content_dirty = true;
            terminal.sync(window, cx);
            assert_eq!(
                terminal.last_content.display_offset, 0,
                "small output should keep following the bottom",
            );
        });

        // While the user has scrolled away, bursts must not yank the viewport.
        window.update_window_entity(&terminal, |terminal, window, cx| {
            terminal.scroll_to_top();
            terminal.sync(window, cx);
            assert_eq!(
                terminal.last_content.display_offset, 62,
                "scrolling to the top should stick",
            );

            let output: Vec<u8> = (0..50)
                .flat_map(|i| format!("more output {i}\r\n").into_bytes())
                .collect();
            terminal.write_output(&output, cx);
            terminal.content_dirty = true;
            terminal.sync(window, cx);

            // The viewport stays put: display_offset grows with the scrollback
            // so the same content remains visible (topmost line unchanged).
            assert_eq!(
                terminal.last_content.display_offset, 112,
                "new output should not yank a scrolled-away viewport",
            );
        });
    }

    #[gpui::test]
    async fn test_middle_click_copies_selection(cx: &mut TestAppContext) {
        let (terminal, window) = init_middle_click_test(cx);

        // Drag-select "hello" (columns 0-4).
        window.update_window_entity(&terminal, |terminal, window, cx| {
            left_mouse_down_at(terminal, point(px(5.0), px(5.0)), cx);
            left_mouse_drag_to(terminal, point(px(95.0), px(5.0)), cx);
            left_mouse_up_at(terminal, point(px(95.0), px(5.0)), cx);
            terminal.sync(window, cx);
            assert!(
                terminal.last_content.selection.is_some(),
                "expected a selection after dragging"
            );
        });

        // Middle-clicking inside the selection copies it, keeping the selection.
        window.update_window_entity(&terminal, |terminal, _window, cx| {
            middle_mouse_down_at(terminal, point(px(45.0), px(5.0)), cx);
            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::Copy(Some(true)))),
                "middle-clicking a selection should enqueue a keep-selection copy"
            );
        });
        window.update_window_entity(&terminal, |terminal, window, cx| {
            terminal.sync(window, cx);
        });

        drop(window);
        let clipboard = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some("hello"));
    }

    #[gpui::test]
    async fn test_middle_click_outside_selection_pastes_clipboard(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("clipboard-content".to_string()))
        });

        let (terminal, window) = init_middle_click_test(cx);

        // Drag-select "hello" so the selection path is exercised.
        window.update_window_entity(&terminal, |terminal, window, cx| {
            left_mouse_down_at(terminal, point(px(5.0), px(5.0)), cx);
            left_mouse_drag_to(terminal, point(px(95.0), px(5.0)), cx);
            left_mouse_up_at(terminal, point(px(95.0), px(5.0)), cx);
            terminal.sync(window, cx);
        });

        // Middle-clicking outside the selection pastes the clipboard.
        window.update_window_entity(&terminal, |terminal, _window, cx| {
            middle_mouse_down_at(terminal, point(px(300.0), px(5.0)), cx);
            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::Copy(_))),
                "middle-clicking outside a selection should not copy"
            );
            let writes = terminal.take_pty_write_log();
            assert!(
                writes.iter().any(|write| write == b"clipboard-content"),
                "middle-clicking outside a selection should paste the clipboard, got {writes:?}"
            );
        });

        // Pasting must not clobber the clipboard.
        drop(window);
        let clipboard = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some("clipboard-content"));
    }

    /// A left click that jitters by a pixel or two (e.g. the window-focusing
    /// click) must not begin a selection, otherwise `copy_on_select` would
    /// overwrite the clipboard. Regression test for #58970.
    #[gpui::test]
    async fn test_terminal_click_jitter_does_not_start_selection(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"hello world\r\n");

        terminal.update(cx, |terminal, cx| {
            left_mouse_down_at(terminal, point(px(50.0), px(10.0)), cx);
            terminal.events.clear();

            // One pixel of movement is below the drag threshold.
            left_mouse_drag_to(terminal, point(px(51.0), px(10.0)), cx);

            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::UpdateSelection(_))),
                "a sub-threshold click jitter should not start a selection"
            );
            assert!(terminal.selection_phase == SelectionPhase::Ended);
        });
    }

    /// A deliberate drag past the threshold must still start a selection.
    #[gpui::test]
    async fn test_terminal_deliberate_drag_starts_selection(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"hello world\r\n");

        terminal.update(cx, |terminal, cx| {
            left_mouse_down_at(terminal, point(px(50.0), px(10.0)), cx);
            terminal.events.clear();

            // Well beyond the drag threshold.
            left_mouse_drag_to(terminal, point(px(90.0), px(10.0)), cx);

            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::UpdateSelection(_))),
                "a deliberate drag should start a selection"
            );
            assert!(terminal.selection_phase == SelectionPhase::Selecting);
        });
    }

    /// With mouse tracking active (e.g. htop), Shift is the escape hatch to
    /// select terminal text. Shift+drag must start a selection rather than being
    /// swallowed as a "extend existing selection" no-op. Regression test for #60254.
    #[gpui::test]
    async fn test_terminal_shift_drag_selects_while_mouse_tracking(cx: &mut TestAppContext) {
        // `?1002h` enables button-event mouse tracking, `?1006h` selects SGR encoding.
        let terminal = init_ctrl_click_hyperlink_test(cx, b"\x1b[?1002h\x1b[?1006hhello world\r\n");

        terminal.update(cx, |terminal, cx| {
            assert!(
                terminal.last_content.mode.intersects(Modes::MOUSE_MODE),
                "mouse tracking should be active"
            );

            let shift = Modifiers {
                shift: true,
                ..Modifiers::none()
            };
            terminal.mouse_down(
                &MouseDownEvent {
                    button: MouseButton::Left,
                    position: point(px(50.0), px(10.0)),
                    modifiers: shift,
                    click_count: 1,
                    first_mouse: true,
                },
                cx,
            );

            // With no selection yet, the shift press must anchor a new selection
            // so the following drag has something to extend.
            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::SetSelection(Some(_)))),
                "shift+click with no existing selection should anchor a selection"
            );
            terminal.events.clear();

            let region = terminal.last_content.terminal_bounds.bounds;
            terminal.mouse_drag(
                &MouseMoveEvent {
                    position: point(px(90.0), px(10.0)),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: shift,
                },
                region,
                cx,
            );

            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::UpdateSelection(_))),
                "shift+drag should extend the selection while mouse tracking is active"
            );
            assert!(terminal.selection_phase == SelectionPhase::Selecting);
        });
    }

    /// Shift+click with a selection already on screen must keep extending it
    /// (the behavior added in #25143), not re-anchor a fresh one.
    #[gpui::test]
    async fn test_terminal_shift_click_extends_existing_selection(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"hello world\r\n");

        terminal.update(cx, |terminal, cx| {
            // A visible selection, as a sync would have populated in production.
            terminal.last_content.selection = Some(SelectionRange {
                start: Point::new(0, 0),
                end: Point::new(0, 5),
                is_block: false,
            });
            terminal.events.clear();

            terminal.mouse_down(
                &MouseDownEvent {
                    button: MouseButton::Left,
                    position: point(px(90.0), px(10.0)),
                    modifiers: Modifiers {
                        shift: true,
                        ..Modifiers::none()
                    },
                    click_count: 1,
                    first_mouse: true,
                },
                cx,
            );

            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::UpdateSelection(_))),
                "shift+click with an existing selection should extend it"
            );
            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::SetSelection(Some(_)))),
                "shift+click should extend, not re-anchor, an existing selection"
            );
        });
    }

    /// Alt+drag must anchor a rectangular selection and must not forward the
    /// press to an application that enabled mouse reporting.
    #[gpui::test]
    async fn test_alt_drag_starts_block_selection(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"abcdef\r\nghijkl\r\n");

        terminal.update(cx, |terminal, cx| {
            let alt = Modifiers {
                alt: true,
                ..Modifiers::none()
            };
            terminal.mouse_down(
                &MouseDownEvent {
                    button: MouseButton::Left,
                    position: point(px(15.0), px(10.0)),
                    modifiers: alt,
                    click_count: 1,
                    first_mouse: true,
                },
                cx,
            );

            assert!(
                terminal.events.iter().any(|event| matches!(
                    event,
                    InternalEvent::SetSelection(Some(selection))
                        if selection.ty == SelectionType::Block
                )),
                "alt+click should anchor a block selection"
            );
            assert!(
                terminal.take_pty_write_log().is_empty(),
                "alt+click must not be reported to the application"
            );

            // Dragging extends the block selection.
            terminal.mouse_drag(
                &MouseMoveEvent {
                    position: point(px(35.0), px(30.0)),
                    pressed_button: Some(MouseButton::Left),
                    modifiers: alt,
                },
                terminal.last_content.terminal_bounds.bounds,
                cx,
            );

            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::UpdateSelection(_)))
            );
            assert!(terminal.selection_phase == SelectionPhase::Selecting);
        });
    }

    /// A block selection must copy the same column span from every line.
    #[gpui::test]
    async fn test_block_selection_copies_rectangle(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"abcdef\r\nghijkl\r\nmnopqr\r\n");

        terminal.update(cx, |terminal, _cx| {
            let mut term = terminal.term.lock();
            let mut selection =
                Selection::new(SelectionType::Block, Point::new(0, 1), SelectionSide::Left);
            selection.update(Point::new(1, 3), SelectionSide::Right);
            set_term_selection(&mut term, Some(&selection));

            assert_eq!(selection_text(&term).as_deref(), Some("bcd\nhij"));

            let content = make_content(&mut term, &terminal.last_content);
            let selection = content
                .selection
                .expect("block selection should be visible");
            assert!(selection.is_block);
            assert_eq!(selection.start, Point::new(0, 1));
            assert_eq!(selection.end, Point::new(1, 3));
        });
    }

    /// Smart selection rules select their whole match and only when the click
    /// lands inside it.
    #[gpui::test]
    async fn test_smart_selection_uses_rules(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"see 192.168.0.1 now\r\n");

        terminal.update(cx, |terminal, _cx| {
            let term = terminal.term.lock();
            let rules: Vec<SmartSelectionRule> = vec![
                settings::SmartSelectionRuleContent {
                    regex: r"\d{1,3}(\.\d{1,3}){3}".to_string(),
                    action: Some(settings::SmartSelectionActionContent::Copy),
                    description: None,
                }
                .into(),
            ];

            let (range, action) = smart_selection_range(&term, Point::new(0, 6), &rules)
                .expect("clicking an IP address should match the rule");
            assert_eq!(range.start(), Point::new(0, 4));
            assert_eq!(range.end(), Point::new(0, 14));
            assert_eq!(action, SmartSelectionAction::Copy);

            assert!(
                smart_selection_range(&term, Point::new(0, 0), &rules).is_none(),
                "clicking outside the match should fall back to word selection"
            );
        });
    }

    #[gpui::test]
    async fn test_basic_terminal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (terminal, completion_rx) = build_test_terminal(cx, "echo", &["hello"]).await;
        assert_eq!(
            completion_rx.recv().await.unwrap(),
            Some(ExitStatus::default())
        );
        assert_content_eventually(&terminal, "hello", cx).await;

        // Inject additional output directly into the emulator (display-only path)
        terminal.update(cx, |term, cx| {
            term.write_output(b"\nfrom_injection", cx);
        });

        let content_after = terminal.update(cx, |term, _| term.get_content());
        assert!(
            content_after.contains("from_injection"),
            "expected injected output to appear, got: {content_after}"
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn test_foreground_process_command_tracks_path_command(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (terminal, completion_rx) =
            build_test_terminal_with_arguments(cx, "sleep".to_string(), vec!["1".to_string()])
                .await;

        assert_foreground_process_command_eventually(&terminal, "sleep", cx).await;

        assert!(
            completion_rx.recv().await.is_ok(),
            "expected terminal completion after sleep exits"
        );
    }

    #[gpui::test]
    async fn test_daemon_exit_closes_the_terminal(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let (event_tx, event_rx) = async_channel::unbounded::<Event>();
        cx.update(|cx| {
            cx.subscribe(&terminal, move |_, event, _| {
                event_tx.send_blocking(event.clone()).ok();
            })
        })
        .detach();

        // A daemon-owned shell that exits cleanly (typed `exit`/Ctrl+D) must
        // close its tab, matching the in-process PTY path.
        terminal.update(cx, |terminal, cx| terminal.mark_exited(0, cx));
        assert!(terminal.update(cx, |terminal, _| terminal.has_exited()));

        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        assert!(
            events.contains(&Event::CloseTerminal),
            "a clean daemon exit should close the tab, got {events:?}"
        );
    }

    #[gpui::test]
    async fn test_daemon_exit_keeps_an_untyped_failure_visible(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let (event_tx, event_rx) = async_channel::unbounded::<Event>();
        cx.update(|cx| {
            cx.subscribe(&terminal, move |_, event, _| {
                event_tx.send_blocking(event.clone()).ok();
            })
        })
        .detach();

        // A shell that dies without any keyboard input stays on screen so its
        // error output is readable, just like a local PTY.
        terminal.update(cx, |terminal, cx| terminal.mark_exited(3, cx));

        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        assert!(
            !events.contains(&Event::CloseTerminal),
            "an untyped failure should keep the tab open, got {events:?}"
        );
    }

    #[gpui::test]
    async fn test_daemon_exit_after_keyboard_input_closes_even_with_nonzero_code(
        cx: &mut TestAppContext,
    ) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let (event_tx, event_rx) = async_channel::unbounded::<Event>();
        cx.update(|cx| {
            cx.subscribe(&terminal, move |_, event, _| {
                event_tx.send_blocking(event.clone()).ok();
            })
        })
        .detach();

        // The user typed `exit` (and the shell, say, exited with an error): the
        // tab still closes, like a local PTY would.
        terminal.update(cx, |terminal, cx| {
            terminal.input(b"exit\r".to_vec());
            terminal.mark_exited(3, cx);
        });

        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        assert!(
            events.contains(&Event::CloseTerminal),
            "a user-initiated exit should close the tab, got {events:?}"
        );
    }

    // TODO should be tested on Linux too, but does not work there well
    #[cfg(target_os = "macos")]
    #[gpui::test(iterations = 10)]
    async fn test_terminal_eof(cx: &mut TestAppContext) {
        init_test(cx);

        cx.executor().allow_parking();

        let (completion_tx, completion_rx) = async_channel::unbounded();
        let builder = cx
            .update(|cx| {
                TerminalBuilder::new(
                    None,
                    None,
                    task::Shell::System,
                    HashMap::default(),
                    SettingsCursorShape::default(),
                    AlternateScroll::On,
                    None,
                    vec![],
                    0,
                    false,
                    0,
                    Some(completion_tx),
                    cx,
                    Vec::new(),
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        // Build an empty command, which will result in a tty shell spawned.
        let terminal = cx.new(|cx| builder.subscribe(cx));

        let (event_tx, event_rx) = async_channel::unbounded::<Event>();
        cx.update(|cx| {
            cx.subscribe(&terminal, move |_, e, _| {
                event_tx.send_blocking(e.clone()).unwrap();
            })
        })
        .detach();
        cx.background_spawn(async move {
            assert_eq!(
                completion_rx.recv().await.unwrap(),
                Some(ExitStatus::default()),
                "EOF should result in the tty shell exiting successfully",
            );
        })
        .detach();

        let first_event = event_rx.recv().await.expect("No wakeup event received");

        terminal.update(cx, |terminal, _| {
            let success = terminal.try_keystroke(&Keystroke::parse("ctrl-d").unwrap(), false);
            assert!(success, "Should have registered ctrl-d sequence");
        });

        let mut all_events = vec![first_event];
        while let Ok(new_event) = event_rx.recv().await {
            all_events.push(new_event.clone());
            if new_event == Event::CloseTerminal {
                break;
            }
        }
        assert!(
            all_events.contains(&Event::CloseTerminal),
            "EOF command sequence should have triggered a TTY terminal exit, but got events: {all_events:?}",
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[gpui::test(iterations = 10)]
    async fn test_terminal_closes_after_nonzero_exit(cx: &mut TestAppContext) {
        init_test(cx);

        cx.executor().allow_parking();

        let builder = cx
            .update(|cx| {
                TerminalBuilder::new(
                    None,
                    None,
                    task::Shell::System,
                    HashMap::default(),
                    SettingsCursorShape::default(),
                    AlternateScroll::On,
                    None,
                    vec![],
                    0,
                    false,
                    0,
                    None,
                    cx,
                    Vec::new(),
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));

        let (event_tx, event_rx) = async_channel::unbounded::<Event>();
        cx.update(|cx| {
            cx.subscribe(&terminal, move |_, e, _| {
                event_tx.send_blocking(e.clone()).unwrap();
            })
        })
        .detach();

        let first_event = event_rx.recv().await.expect("No wakeup event received");

        terminal.update(cx, |terminal, _| {
            terminal.input(b"false\r".to_vec());
        });
        cx.executor().timer(Duration::from_millis(500)).await;
        terminal.update(cx, |terminal, _| {
            terminal.input(b"exit\r".to_vec());
        });

        let mut all_events = vec![first_event];
        while let Ok(new_event) = event_rx.recv().await {
            all_events.push(new_event.clone());
            if new_event == Event::CloseTerminal {
                break;
            }
        }
        assert!(
            all_events.contains(&Event::CloseTerminal),
            "Shell exiting after `false && exit` should close terminal, but got events: {all_events:?}",
        );
    }

    #[gpui::test(iterations = 10)]
    async fn test_terminal_no_exit_on_spawn_failure(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (completion_tx, completion_rx) = async_channel::unbounded();
        let (program, args) = ShellBuilder::new(&Shell::System, false)
            .build(Some("asdasdasdasd".to_owned()), &["@@@@@".to_owned()]);
        let builder = cx
            .update(|cx| {
                TerminalBuilder::new(
                    None,
                    None,
                    task::Shell::WithArguments {
                        program,
                        args,
                        title_override: None,
                    },
                    HashMap::default(),
                    SettingsCursorShape::default(),
                    AlternateScroll::On,
                    None,
                    Vec::new(),
                    0,
                    false,
                    0,
                    Some(completion_tx),
                    cx,
                    Vec::new(),
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));

        let all_events: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
        cx.update({
            let all_events = all_events.clone();
            |cx| {
                cx.subscribe(&terminal, move |_, e, _| {
                    all_events.lock().push(e.clone());
                })
            }
        })
        .detach();
        let completion_check_task = cx.background_spawn(async move {
            // The channel may be closed if the terminal is dropped before sending
            // the completion signal, which can happen with certain task scheduling orders.
            let exit_status = completion_rx.recv().await.ok().flatten();
            if let Some(exit_status) = exit_status {
                assert!(
                    !exit_status.success(),
                    "Wrong shell command should result in a failure"
                );
                #[cfg(target_os = "windows")]
                assert_eq!(exit_status.code(), Some(1));
                #[cfg(not(target_os = "windows"))]
                assert_eq!(exit_status.code(), Some(127)); // code 127 means "command not found" on Unix
            }
        });

        completion_check_task.await;
        cx.executor().timer(Duration::from_millis(500)).await;

        assert!(
            !all_events
                .lock()
                .iter()
                .any(|event| event == &Event::CloseTerminal),
            "Wrong shell command should update the title but not should not close the terminal to show the error message, but got events: {all_events:?}",
        );
    }

    #[test]
    fn test_rgb_for_index() {
        // Test every possible value in the color cube.
        for i in 16..=231 {
            let (r, g, b) = rgb_for_index(i);
            assert_eq!(i, 16 + 36 * r + 6 * g + b);
        }
    }

    #[gpui::test]
    fn test_mouse_to_cell_test(mut rng: StdRng) {
        const ITERATIONS: usize = 10;
        const PRECISION: usize = 1000;

        for _ in 0..ITERATIONS {
            let viewport_cells = rng.random_range(15..20);
            let cell_size =
                rng.random_range(5 * PRECISION..20 * PRECISION) as f32 / PRECISION as f32;

            let size = crate::TerminalBounds {
                cell_width: Pixels::from(cell_size),
                line_height: Pixels::from(cell_size),
                bounds: bounds(
                    GpuiPoint::default(),
                    size(
                        Pixels::from(cell_size * (viewport_cells as f32)),
                        Pixels::from(cell_size * (viewport_cells as f32)),
                    ),
                ),
            };

            let cells = get_cells(size, &mut rng);
            let content = convert_cells_to_content(size, &cells);

            for row in 0..(viewport_cells - 1) {
                let row = row as usize;
                for col in 0..(viewport_cells - 1) {
                    let col = col as usize;

                    let row_offset = rng.random_range(0..PRECISION) as f32 / PRECISION as f32;
                    let col_offset = rng.random_range(0..PRECISION) as f32 / PRECISION as f32;

                    let mouse_pos = point(
                        Pixels::from(col as f32 * cell_size + col_offset),
                        Pixels::from(row as f32 * cell_size + row_offset),
                    );

                    let content_index =
                        content_index_for_mouse(mouse_pos, &content.terminal_bounds);
                    let mouse_cell = content.cells[content_index].character();
                    let real_cell = cells[row][col];

                    assert_eq!(mouse_cell, real_cell);
                }
            }
        }
    }

    #[gpui::test]
    fn test_mouse_to_cell_clamp(mut rng: StdRng) {
        let size = crate::TerminalBounds {
            cell_width: Pixels::from(10.),
            line_height: Pixels::from(10.),
            bounds: bounds(
                GpuiPoint::default(),
                size(Pixels::from(100.), Pixels::from(100.)),
            ),
        };

        let cells = get_cells(size, &mut rng);
        let content = convert_cells_to_content(size, &cells);

        assert_eq!(
            content.cells[content_index_for_mouse(
                point(Pixels::from(-10.), Pixels::from(-10.)),
                &content.terminal_bounds,
            )]
            .character(),
            cells[0][0]
        );
        assert_eq!(
            content.cells[content_index_for_mouse(
                point(Pixels::from(1000.), Pixels::from(1000.)),
                &content.terminal_bounds,
            )]
            .character(),
            cells[9][9]
        );
    }

    #[gpui::test]
    async fn test_set_size_coalesces_pixel_only_changes(cx: &mut TestAppContext) {
        let builder = cx.update(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::Block,
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
        });
        let mut terminal = builder.terminal;

        let base_bounds = TerminalBounds {
            cell_width: Pixels::from(10.),
            line_height: Pixels::from(10.),
            bounds: bounds(
                GpuiPoint::default(),
                size(Pixels::from(100.), Pixels::from(100.)),
            ),
        };

        terminal.set_size(base_bounds);
        terminal.events.clear();
        assert_eq!(terminal.last_content.terminal_bounds, base_bounds);

        // Pixel-only change: height grows by 1px but still the same number of rows/cols.
        let mut pixel_changed = base_bounds;
        pixel_changed.bounds.size.height = Pixels::from(101.);
        terminal.set_size(pixel_changed);
        assert!(terminal.events.is_empty());
        assert_eq!(terminal.last_content.terminal_bounds, pixel_changed);

        // Grid change: height increases enough to add a row.
        let mut grid_changed = base_bounds;
        grid_changed.bounds.size.height = Pixels::from(110.);
        terminal.set_size(grid_changed);
        assert!(matches!(
            terminal.events.back(),
            Some(InternalEvent::Resize(_))
        ));
    }

    fn get_cells(size: TerminalBounds, rng: &mut StdRng) -> Vec<Vec<char>> {
        let mut cells = Vec::new();

        for _ in 0..size.num_lines() {
            let mut row_vec = Vec::new();
            for _ in 0..size.num_columns() {
                let cell_char = rng.sample(distr::Alphanumeric) as char;
                row_vec.push(cell_char)
            }
            cells.push(row_vec)
        }

        cells
    }

    fn convert_cells_to_content(terminal_bounds: TerminalBounds, cells: &[Vec<char>]) -> Content {
        let mut ic = Vec::new();

        for (index, row) in cells.iter().enumerate() {
            for (cell_index, cell_char) in row.iter().enumerate() {
                let mut cell = Cell::default();
                cell.set_character(*cell_char);
                ic.push(IndexedCell {
                    point: Point::new(index as i32, cell_index),
                    cell,
                });
            }
        }

        Content {
            cells: ic,
            terminal_bounds,
            ..Default::default()
        }
    }

    #[gpui::test]
    async fn test_write_init_command_after_startup_clears_without_shell_command(
        cx: &mut TestAppContext,
    ) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"startup output\nprompt", cx);
        });

        let wrote = terminal.update(cx, |terminal, cx| {
            terminal.write_init_command_after_startup(b"agent\r".to_vec(), cx)
        });
        assert!(wrote);
        let content = terminal.update(cx, |terminal, _| terminal.get_content());
        assert!(
            !content.contains("startup output"),
            "startup output should be cleared internally before writing the init command"
        );
        let input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log, vec![b"agent\r".to_vec()]);
    }

    #[gpui::test]
    async fn test_write_init_command_after_startup_skips_after_keyboard_input(
        cx: &mut TestAppContext,
    ) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let wrote = terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"startup output\nprompt", cx);
            terminal.input(b"user input".to_vec());
            terminal.write_init_command_after_startup(b"agent\r".to_vec(), cx)
        });
        assert!(!wrote);
        let content = terminal.update(cx, |terminal, _| terminal.get_content());
        assert!(
            content.contains("startup output"),
            "startup output should be left alone when the init command is skipped"
        );
        let input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log, vec![b"user input".to_vec()]);
    }

    #[gpui::test]
    async fn test_write_init_command_after_startup_skips_after_child_exit(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"shell failed to start\nprompt", cx);
            #[cfg(unix)]
            let exit_status =
                <ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(1 << 8);
            #[cfg(windows)]
            let exit_status = <ExitStatus as std::os::windows::process::ExitStatusExt>::from_raw(1);
            terminal.register_task_finished(Some(exit_status), cx);
        });

        let wrote = terminal.update(cx, |terminal, cx| {
            terminal.write_init_command_after_startup(b"agent\r".to_vec(), cx)
        });
        assert!(!wrote);
        let content = terminal.update(cx, |terminal, _| terminal.get_content());
        assert!(
            content.contains("shell failed to start"),
            "startup failure output should be preserved when the init command is skipped"
        );
        let input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
        assert!(
            input_log.is_empty(),
            "init command should not be written after the child has exited, got {input_log:?}"
        );
    }

    #[gpui::test]
    async fn test_write_output_converts_lf_to_crlf(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        // Test simple LF conversion
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"line1\nline2\n", cx);
        });

        // Get the content by directly accessing the term
        let content = terminal.update(cx, |terminal, _cx| {
            let mut term = terminal.term.lock_unfair();
            make_content(&mut term, &terminal.last_content)
        });

        // If LF is properly converted to CRLF, each line should start at column 0
        // The diagonal staircase bug would cause increasing column positions

        // Get the cells and check that lines start at column 0
        let cells = &content.cells;
        let mut line1_col0 = false;
        let mut line2_col0 = false;

        for cell in cells {
            if cell.character() == 'l' && cell.point.column == 0 {
                if cell.point.line == 0 && !line1_col0 {
                    line1_col0 = true;
                } else if cell.point.line == 1 && !line2_col0 {
                    line2_col0 = true;
                }
            }
        }

        assert!(line1_col0, "First line should start at column 0");
        assert!(line2_col0, "Second line should start at column 0");
    }

    #[gpui::test]
    async fn test_display_only_replay_uses_source_grid_size(cx: &mut TestAppContext) {
        const COLUMNS: usize = 184;
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only_with_grid_size(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
                COLUMNS,
                40,
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, _cx| {
            let bounds = terminal.last_content().terminal_bounds;
            assert_eq!(bounds.num_columns(), COLUMNS);
            assert_eq!(bounds.num_lines(), 40);
        });

        // zsh emits this width-dependent marker (PROMPT_SP) when the previous
        // command left a partial line. Parsing it at a narrower default width
        // wraps the padding early and leaves PROMPT> in the middle of a row.
        let mut output = b"hello\x1b[1m\x1b[7m%\x1b[27m\x1b[1m\x1b[0m".to_vec();
        output.extend(std::iter::repeat(b' ').take(COLUMNS - 1));
        output.extend_from_slice(b"\r \rPROMPT> ");
        terminal.update(cx, |terminal, cx| terminal.write_output(&output, cx));

        let snapshot = terminal.update(cx, |terminal, _cx| terminal.screen_snapshot());
        let prompt_start = snapshot
            .cells
            .iter()
            .find(|cell| cell.text == "P")
            .expect("prompt should be visible");
        assert_eq!(
            (prompt_start.row, prompt_start.column),
            (1, 0),
            "prompt should start a new row at column zero"
        );
    }

    #[gpui::test]
    async fn test_write_output_refreshes_painted_content(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let window = cx.add_empty_window();
        let terminal = window.new(|cx| {
            TerminalBuilder::new_display_only_with_bounds(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
                TerminalBounds::new(
                    px(10.0),
                    px(10.0),
                    bounds(point(px(0.0), px(0.0)), size(px(400.0), px(400.0))),
                ),
            )
            .subscribe(cx)
        });

        // The first frame syncs the initial snapshot and clears the dirty flag.
        window.update_window_entity(&terminal, |terminal, window, cx| {
            terminal.write_output(b"before\r\n", cx);
            terminal.sync(window, cx);
            assert_eq!(terminal.last_content.cursor.point.line, 1);
        });

        // Output that arrives with no keyboard input or resize still has to reach
        // `last_content`, which is what the view paints. Without this, terminals
        // backed by the daemon look frozen between keystrokes.
        window.update_window_entity(&terminal, |terminal, window, cx| {
            terminal.write_output(b"after\r\n", cx);
            terminal.sync(window, cx);
            assert_eq!(
                terminal.last_content.cursor.point.line, 2,
                "new output should update the painted snapshot",
            );
        });
    }

    #[gpui::test]
    async fn test_write_output_displays_kitty_graphics(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b_Ga=t,t=1,f=100;\x1b\\", cx);
        });

        // A 1x1 RGBA red pixel, transmitted in two chunks and placed.
        let pixels = [255, 0, 0, 255];
        let mut seq = format!("\x1b_Ga=t,t=1,f=32,s=1,v=1;").into_bytes();
        seq.extend_from_slice(&pixels);
        seq.extend_from_slice(b"\x1b\\");
        seq.extend_from_slice(b"\x1b_Ga=p,i=1,c=1,r=1\x1b\\");
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(&seq, cx);
        });

        terminal.update(cx, |terminal, _cx| {
            let mut term = terminal.term.lock_unfair();
            let content = make_content(&mut term, &terminal.last_content);
            assert_eq!(content.images.len(), 1, "one image should be placed");
            let image = &content.images[0];
            assert_eq!(image.cols, 1);
            assert_eq!(image.rows, 1);
            assert_eq!(image.image.width, 1);
            assert_eq!(image.image.height, 1);
            assert_eq!(image.image.rgba.as_slice(), &pixels[..]);

            // Images can be deleted via the kitty protocol.
            term.gc_images();
            term.image_state_mut().clear();
            let content = make_content(&mut term, &terminal.last_content);
            assert!(content.images.is_empty());
        });
    }

    #[gpui::test]
    async fn test_paste_normalizes_line_endings(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let refresh_modes = |terminal: &mut Terminal| {
            let mut term = terminal.term.lock();
            terminal.last_content = make_content(&mut term, &terminal.last_content);
        };

        // With bracketed paste, CRLF and lone CR collapse into one line break
        // each instead of being inserted twice.
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b[?2004h", cx);
            refresh_modes(terminal);
            assert!(terminal.last_content.mode.contains(Modes::BRACKETED_PASTE));

            terminal.paste("one\r\ntwo\r\nthree");
            terminal.paste("lone\rcr");
            assert_eq!(
                terminal.take_input_log(),
                vec![
                    b"\x1b[200~one\ntwo\nthree\x1b[201~".to_vec(),
                    b"\x1b[200~lone\ncr\x1b[201~".to_vec(),
                ]
            );
        });

        // Without bracketed paste, line breaks are still sent as carriage
        // returns so the program sees plain Enter keys.
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b[?2004l", cx);
            refresh_modes(terminal);
            assert!(!terminal.last_content.mode.contains(Modes::BRACKETED_PASTE));

            terminal.paste("one\r\ntwo");
            terminal.paste("plain\ntext");
            assert_eq!(
                terminal.take_input_log(),
                vec![b"one\rtwo".to_vec(), b"plain\rtext".to_vec()]
            );
        });
    }

    #[gpui::test]
    async fn test_kitty_key_event_types_are_written(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let refresh_modes = |terminal: &mut Terminal| {
            let mut term = terminal.term.lock();
            terminal.last_content = make_content(&mut term, &terminal.last_content);
        };

        terminal.update(cx, |terminal, cx| {
            // Flag 1 alone: ambiguous keys are CSI u, but releases are not
            // requested and must not be emitted.
            terminal.write_output(b"\x1b[=1u", cx);
            refresh_modes(terminal);
            terminal.take_input_log();

            let ctrl_c = Keystroke::parse("ctrl-c").unwrap();
            assert!(terminal.try_key_event(&ctrl_c, KeyEventType::Press, false));
            assert!(!terminal.try_key_event(&ctrl_c, KeyEventType::Release, false));
            assert_eq!(terminal.take_input_log(), vec![b"\x1b[99;5u".to_vec()]);
        });

        terminal.update(cx, |terminal, cx| {
            // Flags 1 + 2: report press, repeat and release.
            terminal.write_output(b"\x1b[=3u", cx);
            refresh_modes(terminal);
            terminal.take_input_log();

            let ctrl_c = Keystroke::parse("ctrl-c").unwrap();
            assert!(terminal.try_key_event(&ctrl_c, KeyEventType::Press, false));
            assert!(terminal.try_key_event(&ctrl_c, KeyEventType::Repeat, false));
            assert!(terminal.try_key_event(&ctrl_c, KeyEventType::Release, false));
            assert_eq!(
                terminal.take_input_log(),
                vec![
                    b"\x1b[99;5u".to_vec(),
                    b"\x1b[99;5:2u".to_vec(),
                    b"\x1b[99;5:3u".to_vec(),
                ]
            );
        });

        terminal.update(cx, |terminal, cx| {
            // Flags 8 + 16: every key is an escape code and carries its text.
            terminal.write_output(b"\x1b[=24u", cx);
            refresh_modes(terminal);
            terminal.take_input_log();

            let a = Keystroke::parse("a").unwrap();
            assert!(terminal.try_key_event(&a, KeyEventType::Press, false));
            assert_eq!(terminal.take_input_log(), vec![b"\x1b[97;;97u".to_vec()]);
        });
    }

    #[gpui::test]
    async fn test_command_finish_resets_stale_kitty_keyboard_mode(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let refresh_modes = |terminal: &mut Terminal| {
            let mut term = terminal.term.lock();
            terminal.last_content = make_content(&mut term, &terminal.last_content);
        };

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b[=1u", cx);
            refresh_modes(terminal);
            terminal.take_input_log();

            let ctrl_c = Keystroke::parse("ctrl-c").unwrap();
            assert!(terminal.try_key_event(&ctrl_c, KeyEventType::Press, false));
            assert_eq!(terminal.take_input_log(), vec![b"\x1b[99;5u".to_vec()]);

            terminal.process_event(TerminalBackendEvent::CommandFinished(Some(0)), cx);
            refresh_modes(terminal);
            assert!(
                !terminal
                    .last_content
                    .mode
                    .intersects(Modes::KITTY_KEYBOARD_PROTOCOL)
            );

            assert!(terminal.try_key_event(&ctrl_c, KeyEventType::Press, false));
            assert_eq!(terminal.take_input_log(), vec![b"\x03".to_vec()]);

            // The keyboard mode stack must be cleared too. Otherwise leaving and
            // re-entering the alternate screen restores the stale CSI-u mode.
            terminal.write_output(b"\x1b[=1u\x1b[?1049h\x1b[=1u", cx);
            terminal.process_event(TerminalBackendEvent::CommandFinished(Some(0)), cx);
            terminal.write_output(b"\x1b[?1049h", cx);
            refresh_modes(terminal);
            assert!(
                !terminal
                    .last_content
                    .mode
                    .intersects(Modes::KITTY_KEYBOARD_PROTOCOL)
            );

            assert!(terminal.try_key_event(&ctrl_c, KeyEventType::Press, false));
            assert_eq!(terminal.take_input_log(), vec![b"\x03".to_vec()]);
        });
    }

    #[gpui::test]
    async fn test_visible_hints_cover_builtins_and_custom_rules(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only_with_bounds(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
                TerminalBounds::new(
                    px(10.0),
                    px(10.0),
                    bounds(point(px(0.0), px(0.0)), size(px(1200.0), px(200.0))),
                ),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(
                b"https://example.com abc1234 550e8400-e29b-41d4-a716-446655440000 192.168.1.10 #42\r\n",
                cx,
            );
        });

        let rule = HintRule {
            name: Some("Issue".to_string()),
            regex: r"#\d+".to_string(),
            compiled: Some(Regex::new(r"#\d+").unwrap()),
            action: HintAction::Copy,
        };
        let hints = terminal.update(cx, |terminal, _| terminal.visible_hints(&[rule]));

        assert!(
            hints
                .iter()
                .any(|hint| hint.kind == HintKind::Url && hint.text == "https://example.com")
        );
        assert!(
            hints
                .iter()
                .any(|hint| hint.kind == HintKind::GitHash && hint.text == "abc1234")
        );
        assert!(hints.iter().any(|hint| {
            hint.kind == HintKind::Uuid && hint.text == "550e8400-e29b-41d4-a716-446655440000"
        }));
        assert!(
            hints
                .iter()
                .any(|hint| hint.kind == HintKind::Ip && hint.text == "192.168.1.10")
        );
        let custom = hints
            .iter()
            .find(|hint| hint.kind == HintKind::Custom)
            .expect("custom hint should be present");
        assert_eq!(custom.text, "#42");
        assert_eq!(custom.label.as_deref(), Some("Issue"));
        assert_eq!(custom.action, HintAction::Copy);
    }

    #[gpui::test]
    async fn test_chafa_style_kitty_output(cx: &mut TestAppContext) {
        use base64::Engine as _;
        use image::ImageEncoder as _;
        // Mimics chafa's exact encoding: `a=T`, PNG (f=100) with source
        // dimensions (s/v), cell size (c/r) and 4KiB base64 chunks.
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let rgba = image::RgbaImage::from_pixel(8, 4, image::Rgba([12, 34, 56, 255]));
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                rgba.as_raw().as_slice(),
                8,
                4,
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);

        let mut seq = Vec::new();
        for (i, chunk) in b64.as_bytes().chunks(4096).enumerate() {
            let more = if i + 1 < b64.as_bytes().chunks(4096).count() {
                1
            } else {
                0
            };
            seq.extend_from_slice(format!("\x1b_Ga=T,f=100,s=8,v=4,c=4,r=2,m={more};").as_bytes());
            seq.extend_from_slice(chunk);
            seq.extend_from_slice(b"\x1b\\");
        }

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(&seq, cx);
        });

        terminal.update(cx, |terminal, _cx| {
            let mut term = terminal.term.lock_unfair();
            let content = make_content(&mut term, &terminal.last_content);
            assert_eq!(
                content.images.len(),
                1,
                "chafa-style output should place one image"
            );
            let image = &content.images[0];
            assert_eq!(image.image.width, 8);
            assert_eq!(image.image.height, 4);
            // a=T advances the cursor past the placement.
            assert_eq!(image.point.column, 0);
        });
    }

    #[gpui::test]
    async fn test_write_output_preserves_existing_crlf(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        // Test that existing CRLF doesn't get doubled
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"line1\r\nline2\r\n", cx);
        });

        // Get the content by directly accessing the term
        let content = terminal.update(cx, |terminal, _cx| {
            let mut term = terminal.term.lock_unfair();
            make_content(&mut term, &terminal.last_content)
        });

        let cells = &content.cells;

        // Check that both lines start at column 0
        let mut found_lines_at_column_0 = 0;
        for cell in cells {
            if cell.character() == 'l' && cell.point.column == 0 {
                found_lines_at_column_0 += 1;
            }
        }

        assert!(
            found_lines_at_column_0 >= 2,
            "Both lines should start at column 0"
        );
    }

    #[gpui::test]
    async fn test_write_output_preserves_bare_cr(cx: &mut TestAppContext) {
        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        // Test that bare CR (without LF) is preserved
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"hello\rworld", cx);
        });

        // Get the content by directly accessing the term
        let content = terminal.update(cx, |terminal, _cx| {
            let mut term = terminal.term.lock_unfair();
            make_content(&mut term, &terminal.last_content)
        });

        let cells = &content.cells;

        // Check that we have "world" at the beginning of the line
        let mut text = String::new();
        for cell in cells.iter().take(5) {
            if cell.point.line == 0 {
                text.push(cell.character());
            }
        }

        assert!(
            text.starts_with("world"),
            "Bare CR should allow overwriting: got '{}'",
            text
        );
    }

    #[gpui::test]
    async fn test_display_only_write_output_ignores_osc52(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.write_to_clipboard(ClipboardItem::new_string("original".to_string()));
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]52;c;b3ZlcndyaXR0ZW4=\x07", cx);
        });
        cx.run_until_parked();

        let clipboard_text = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard_text.as_deref(), Some("original"));
    }

    #[gpui::test]
    async fn screen_snapshot_reports_styled_cells_and_cursor(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only_with_bounds(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
                // 20 columns × 10 lines.
                TerminalBounds::new(
                    px(10.0),
                    px(10.0),
                    bounds(point(px(0.0), px(0.0)), size(px(200.0), px(100.0))),
                ),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b[1;31mhello", cx);
        });
        cx.run_until_parked();

        let snapshot = terminal.update(cx, |terminal, _cx| terminal.screen_snapshot());

        assert_eq!(snapshot.columns, 20);
        assert_eq!(snapshot.rows, 10);
        assert!(!snapshot.alternate_screen);
        assert_eq!(snapshot.display_offset, 0);

        let first_row: String = snapshot
            .cells
            .iter()
            .filter(|cell| cell.row == 0)
            .map(|cell| cell.text.as_str())
            .collect();
        assert!(first_row.starts_with("hello"), "row 0: {first_row:?}");

        let bold_cell = &snapshot.cells[0];
        assert_eq!(bold_cell.text, "h");
        assert!(bold_cell.bold, "SGR 1 must be reported");
        assert!(
            bold_cell.foreground != snapshot.cells[10].foreground,
            "SGR 31 must change the foreground away from the default"
        );
        assert!(!snapshot.cells[10].bold);

        let cursor = snapshot.cursor.expect("the cursor is on screen");
        assert_eq!(cursor.row, 0);
        assert_eq!(cursor.column, 5);
    }

    #[gpui::test]
    async fn test_display_only_terminal_tracks_osc7_working_directory(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        // Daemon-backed sessions are display-only, so the directory the shell
        // reports via OSC 7 is the only source for the tab/sidebar name. It used
        // to be ignored, leaving every terminal labelled "Terminal".
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file:///work/terry\x07", cx);
        });
        cx.run_until_parked();

        terminal.update(cx, |terminal, _cx| {
            assert_eq!(
                terminal.working_directory(),
                Some(PathBuf::from("/work/terry"))
            );
            assert_eq!(terminal.title(true), "terry");
        });
    }

    #[gpui::test]
    async fn test_display_only_terminal_reports_remote_ssh_directory(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        // The local shell reports its own directory first: this is not a remote
        // terminal yet.
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file://localhost/home/solos\x07", cx);
        });
        cx.run_until_parked();
        terminal.update(cx, |terminal, _cx| {
            assert_eq!(terminal.ssh_session(), None);
            assert_eq!(terminal.remote_working_directory(), None);
            assert_eq!(
                terminal.display_working_directory(),
                Some(PathBuf::from("/home/solos"))
            );
        });

        // The remote shell's integration reports from the remote host.
        terminal.update(cx, |terminal, cx| {
            // This terminal was launched as `ssh web`, so the launch-time
            // destination is known before any remote output arrives.
            terminal.set_ssh_destination(Some("web".to_string()));
            terminal.write_output(b"\x1b]7;file://build-box/srv/www\x07", cx);
        });
        cx.run_until_parked();
        terminal.update(cx, |terminal, _cx| {
            assert_eq!(
                terminal.ssh_session(),
                Some(SshSession {
                    destination: "build-box".into()
                })
            );
            assert_eq!(
                terminal.remote_working_directory(),
                Some(PathBuf::from("/srv/www"))
            );
            // Both the sidebar and the tab name follow the remote folder.
            assert_eq!(
                terminal.display_working_directory(),
                Some(PathBuf::from("/srv/www"))
            );
            assert_eq!(terminal.title(true), "www");
            assert!(terminal.is_remote_session());
        });

        // Returning to a local prompt clears the SSH state even though the
        // launch-time destination is still recorded.
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file://localhost/home/solos\x07", cx);
        });
        cx.run_until_parked();
        terminal.update(cx, |terminal, _cx| {
            assert_eq!(terminal.ssh_session(), None);
            assert_eq!(terminal.remote_working_directory(), None);
            assert!(!terminal.is_remote_session());
            assert_eq!(
                terminal.display_working_directory(),
                Some(PathBuf::from("/home/solos"))
            );
        });
    }

    #[gpui::test]
    async fn test_display_only_terminal_detects_ssh_from_running_command(cx: &mut TestAppContext) {
        use base64::Engine as _;

        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        let encode =
            |command: &str| base64::engine::general_purpose::STANDARD.encode(command.as_bytes());
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file://localhost/home/solos\x07", cx);
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07", cx);
            terminal.write_output(b"ssh -p 2222 alice@web\r\n", cx);
            terminal.write_output(
                format!("\x1b]133;C;{}\x07", encode("ssh -p 2222 alice@web")).as_bytes(),
                cx,
            );
        });
        cx.run_until_parked();

        terminal.update(cx, |terminal, _| {
            assert_eq!(
                terminal.ssh_session(),
                Some(SshSession {
                    destination: "alice@web".into()
                }),
                "a display-only terminal must recognize the local ssh command"
            );
        });

        // The remote shell reports the same hostname as this machine, so OSC 7
        // alone cannot identify it as remote.
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file://localhost/home/alice\x07", cx);
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07ls\r\n", cx);
            terminal.write_output(format!("\x1b]133;C;{}\x07", encode("ls")).as_bytes(), cx);
            terminal.write_output(b"file.txt\r\n\x1b]133;D;0\x07", cx);
        });
        cx.run_until_parked();

        terminal.update(cx, |terminal, _| {
            assert_eq!(
                terminal.ssh_session(),
                Some(SshSession {
                    destination: "alice@web".into()
                }),
                "commands run inside the SSH session must not clear the outer hint"
            );
        });

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]133;D;0\x07", cx);
            terminal.write_output(b"\x1b]7;file://localhost/home/solos\x07", cx);
        });
        cx.run_until_parked();

        terminal.update(cx, |terminal, _| {
            assert_eq!(
                terminal.ssh_session(),
                None,
                "the outer ssh command ending must re-enable local state"
            );
        });
    }

    /// A command that takes over the PTY without printing anything (`ssh host`
    /// while it connects) must still be noticed.
    ///
    /// The foreground-process snapshot used to be refreshed only when the
    /// terminal *wrote output*, so a silent command was invisible: the status
    /// bar kept reporting a local shell until the login banner arrived, and
    /// never updated when the server said nothing at all.
    #[cfg(unix)]
    #[gpui::test]
    async fn test_silent_foreground_command_is_reported_after_command_start(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        cx.executor().allow_parking();

        // An interactive shell, like the one a user types `ssh host` into.
        let builder = cx
            .update(|cx| {
                TerminalBuilder::new(
                    None,
                    None,
                    task::Shell::WithArguments {
                        program: "sh".to_string(),
                        args: vec!["-i".to_string()],
                        title_override: None,
                    },
                    HashMap::default(),
                    SettingsCursorShape::default(),
                    AlternateScroll::On,
                    None,
                    vec![],
                    0,
                    false,
                    0,
                    None,
                    cx,
                    vec![],
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));
        cx.background_executor
            .timer(Duration::from_millis(300))
            .await;
        // A silent, long-running foreground command.
        terminal.update(cx, |terminal, _| terminal.paste("sleep 60\n"));

        // Let the echo of the typed line settle, so the only remaining thing
        // that may refresh the snapshot is the shell integration's
        // `OSC 133;C` report below. The cached value is cleared first, so the
        // assertion cannot pass on a stale-but-correct value.
        cx.background_executor
            .timer(Duration::from_millis(400))
            .await;
        terminal.update(cx, |terminal, _| {
            if let TerminalType::Pty { info, .. } = &terminal.terminal_type {
                *info.current.write() = None;
            }
        });
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]133;C\x07", cx);
        });
        cx.background_executor
            .timer(Duration::from_millis(600))
            .await;

        terminal.update(cx, |terminal, _| {
            assert_eq!(
                terminal.foreground_process_command_name().as_deref(),
                Some("sleep"),
                "a silent foreground command must still be reported"
            );
            if let TerminalType::Pty { info, .. } = &terminal.terminal_type {
                info.kill_current_process();
            }
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn test_pty_ssh_session_falls_back_to_the_local_command_hint(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.executor().allow_parking();

        let (terminal, _completion_rx) = build_test_terminal(cx, "sh", &["-i"]).await;

        terminal.update(cx, |terminal, _| {
            // The shell is still the foreground process while `ssh` starts.
            terminal.ssh_command_hint = Some(SshCommandHint {
                destination: "alice@web".into(),
                depth: 1,
            });
            assert_eq!(
                terminal.ssh_session(),
                Some(SshSession {
                    destination: "alice@web".into()
                }),
                "the command marker must cover the process-snapshot hand-off"
            );
            assert!(terminal.is_remote_session());

            // A local prompt after the remote session clears the marker.
            terminal.local_osc7_after_remote = true;
            assert_eq!(terminal.ssh_session(), None);
            assert!(!terminal.is_remote_session());
        });
    }

    #[test]
    fn ssh_destination_skips_option_values() {
        let argv = [
            "ssh",
            "-o",
            "ServerAliveInterval=30",
            "-p",
            "2222",
            "-i",
            "/home/solos/.ssh/id_web",
            "-t",
            "alice@web",
            "tmux",
            "attach",
        ]
        .map(str::to_string);
        assert_eq!(
            ssh_destination_from_argv(&argv).as_deref(),
            Some("alice@web")
        );
    }

    #[test]
    fn ssh_destination_handles_compact_options_and_separator() {
        let argv = [
            "ssh",
            "-vvv",
            "-p2222",
            "-i~/.ssh/id_web",
            "--",
            "-remote-host",
        ]
        .map(str::to_string);
        assert_eq!(ssh_destination(&argv).as_deref(), Some("-remote-host"));
    }

    #[test]
    fn ssh_destination_ignores_non_ssh_processes() {
        let argv = ["zsh"].map(str::to_string);
        assert_eq!(ssh_destination_from_argv(&argv), None);
        // An `ssh.exe` path on Windows is still recognised.
        let argv = ["C:\\Windows\\System32\\OpenSSH\\ssh.exe", "web"].map(str::to_string);
        assert_eq!(ssh_destination_from_argv(&argv).as_deref(), Some("web"));
    }

    #[test]
    fn ssh_destination_is_inferred_from_running_command_text() {
        assert_eq!(
            ssh_destination_from_command_text("ssh -p 2222 alice@web", ShellKind::Posix).as_deref(),
            Some("alice@web")
        );
        assert_eq!(
            ssh_destination_from_command_text(
                "FOO=bar command ssh -o ServerAliveInterval=30 web",
                ShellKind::Posix,
            )
            .as_deref(),
            Some("web")
        );
        assert_eq!(
            ssh_destination_from_command_text("sudo -u deploy ssh web", ShellKind::Posix)
                .as_deref(),
            Some("web")
        );
        assert_eq!(
            ssh_destination_from_command_text("grep ssh notes.txt", ShellKind::Posix),
            None
        );
    }

    #[test]
    fn local_hostnames_are_not_remote() {
        assert!(is_local_hostname("localhost"));
        assert!(is_local_hostname("127.0.0.1"));
        assert!(is_local_hostname(""));
        if let Some(host) = sysinfo::System::host_name() {
            assert!(is_local_hostname(&host));
            // A fully qualified name of this machine is local too.
            assert!(is_local_hostname(&format!("{host}.example.com")));
        }
        assert!(!is_local_hostname("build-box"));
    }

    #[gpui::test]
    async fn test_display_only_terminal_seeds_initial_working_directory(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        terminal.update(cx, |terminal, cx| {
            terminal.set_initial_working_directory(Some(PathBuf::from("/work/terry")), cx);
        });
        terminal.update(cx, |terminal, _cx| {
            assert_eq!(
                terminal.working_directory(),
                Some(PathBuf::from("/work/terry"))
            );
            assert_eq!(terminal.title(true), "terry");
        });

        // Once the shell reports its own directory, that wins.
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file:///work/other\x07", cx);
        });
        cx.run_until_parked();
        terminal.update(cx, |terminal, _cx| {
            assert_eq!(
                terminal.working_directory(),
                Some(PathBuf::from("/work/other"))
            );
            assert_eq!(terminal.title(true), "other");
        });
    }

    #[gpui::test]
    async fn test_display_only_terminal_title_falls_back_and_truncates(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let terminal = cx.new(|cx| {
            TerminalBuilder::new_display_only(
                SettingsCursorShape::default(),
                AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });

        // Editor previews and other plain display-only terminals keep the old
        // label, since nothing ever reports a directory for them.
        terminal.update(cx, |terminal, _cx| {
            assert_eq!(terminal.working_directory(), None);
            assert_eq!(terminal.title(true), "Terminal");
            assert_eq!(terminal.title(false), "Terminal");
        });

        let directory = "abcdefghijklmnopqrstuvwxyz0123";
        let output = format!("\x1b]7;file:///work/{directory}\x07");
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(output.as_bytes(), cx);
        });
        cx.run_until_parked();

        terminal.update(cx, |terminal, _cx| {
            assert_eq!(terminal.title(false), directory);
            let truncated = terminal.title(true);
            assert_eq!(truncated, format!("{}…", &directory[..25]));
            assert_eq!(truncated.chars().count(), 26);
        });
    }

    #[gpui::test]
    async fn test_hyperlink_ctrl_click_same_position(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"Visit https://zed.dev/ for more\r\n");

        terminal.update(cx, |terminal, cx| {
            let click_position = point(px(80.0), px(10.0));
            ctrl_mouse_down_at(terminal, click_position, cx);
            ctrl_mouse_up_at(terminal, click_position, cx);

            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, true))),
                "Should have ProcessHyperlink event when ctrl+clicking on same hyperlink position"
            );
        });
    }

    #[gpui::test]
    async fn test_hyperlink_ctrl_click_same_position_in_mouse_mode(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"Visit https://zed.dev/ for more\r\n");

        terminal.update(cx, |terminal, cx| {
            terminal.last_content.mode = Modes::MOUSE_MODE;

            let click_position = point(px(80.0), px(10.0));
            ctrl_mouse_down_at(terminal, click_position, cx);
            ctrl_mouse_up_at(terminal, click_position, cx);

            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, true))),
                "Should have ProcessHyperlink event when ctrl+clicking on same hyperlink position in mouse mode"
            );
            assert!(
                terminal.take_pty_write_log().is_empty(),
                "a consumed link click must not be reported to the PTY"
            );
        });
    }

    #[gpui::test]
    async fn test_hyperlink_ctrl_click_mismatch_in_mouse_mode_consumes_gesture(
        cx: &mut TestAppContext,
    ) {
        let terminal = init_ctrl_click_hyperlink_test(
            cx,
            b"Visit https://zed.dev/ for more\r\nThis is another line\r\n",
        );

        terminal.update(cx, |terminal, cx| {
            terminal.last_content.mode = Modes::MOUSE_MODE;
            terminal.take_pty_write_log();

            let down_position = point(px(80.0), px(10.0));
            let up_position = point(px(10.0), px(30.0));

            ctrl_mouse_down_at(terminal, down_position, cx);
            terminal.mouse_move(
                &MouseMoveEvent {
                    position: up_position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::secondary_key(),
                },
                cx,
            );
            ctrl_mouse_up_at(terminal, up_position, cx);

            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, _))),
                "Should NOT open a link when press and release land on different hyperlinks"
            );
            let pty_writes = terminal.take_pty_write_log();
            assert!(
                pty_writes.is_empty(),
                "a captured press must consume the whole gesture, but reports leaked to the PTY: {pty_writes:?}"
            );
        });
    }

    #[gpui::test]
    async fn test_plain_click_on_hyperlink_in_mouse_mode_is_reported(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"Visit https://zed.dev/ for more\r\n");

        terminal.update(cx, |terminal, cx| {
            terminal.last_content.mode = Modes::MOUSE_MODE;
            terminal.take_pty_write_log();

            let click_position = point(px(80.0), px(10.0));
            left_mouse_down_at(terminal, click_position, cx);
            left_mouse_up_at(terminal, click_position, cx);

            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, _))),
                "a plain click must not open a link"
            );
            let pty_writes = terminal.take_pty_write_log();
            assert_eq!(
                pty_writes.len(),
                2,
                "expected press and release reports, got {pty_writes:?}"
            );
        });
    }

    #[gpui::test]
    async fn test_ctrl_click_on_non_hyperlink_in_mouse_mode_is_reported(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"Visit https://zed.dev/ for more\r\n");

        terminal.update(cx, |terminal, cx| {
            terminal.last_content.mode = Modes::MOUSE_MODE;
            terminal.take_pty_write_log();

            // Past the end of the line: nothing link-like under the cursor.
            let click_position = point(px(370.0), px(10.0));
            ctrl_mouse_down_at(terminal, click_position, cx);
            ctrl_mouse_up_at(terminal, click_position, cx);

            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, _))),
                "a secondary click off a link must not open anything"
            );
            let pty_writes = terminal.take_pty_write_log();
            assert_eq!(
                pty_writes.len(),
                2,
                "expected press and release reports, got {pty_writes:?}"
            );
        });
    }

    #[gpui::test]
    async fn test_ctrl_click_in_mouse_mode_forwards_when_setting_disabled(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"Visit https://zed.dev/ for more\r\n");

        cx.update_global(|store: &mut settings::SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .terminal
                    .get_or_insert_default()
                    .open_links_in_mouse_mode = Some(false);
            });
        });

        terminal.update(cx, |terminal, cx| {
            terminal.last_content.mode = Modes::MOUSE_MODE;

            let click_position = point(px(80.0), px(10.0));
            ctrl_mouse_down_at(terminal, click_position, cx);
            ctrl_mouse_up_at(terminal, click_position, cx);

            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, _))),
                "with the setting disabled, ctrl+click must not open links in mouse mode"
            );
            let pty_writes = terminal.take_pty_write_log();
            assert_eq!(
                pty_writes.len(),
                2,
                "expected press and release reports, got {pty_writes:?}"
            );
        });
    }

    #[gpui::test]
    async fn test_hyperlink_ctrl_click_drag_outside_bounds(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(
            cx,
            b"Visit https://zed.dev/ for more\r\nThis is another line\r\n",
        );

        terminal.update(cx, |terminal, cx| {
            let down_position = point(px(80.0), px(10.0));
            let up_position = point(px(10.0), px(50.0));

            ctrl_mouse_down_at(terminal, down_position, cx);
            ctrl_mouse_move_to(terminal, up_position, cx);
            ctrl_mouse_up_at(terminal, up_position, cx);

            assert!(
                !terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, _))),
                "Should NOT have ProcessHyperlink event when dragging outside the hyperlink"
            );
        });
    }

    #[gpui::test]
    async fn test_hyperlink_ctrl_click_drag_within_bounds(cx: &mut TestAppContext) {
        let terminal = init_ctrl_click_hyperlink_test(cx, b"Visit https://zed.dev/ for more\r\n");

        terminal.update(cx, |terminal, cx| {
            let down_position = point(px(70.0), px(10.0));
            let up_position = point(px(130.0), px(10.0));

            ctrl_mouse_down_at(terminal, down_position, cx);
            ctrl_mouse_move_to(terminal, up_position, cx);
            ctrl_mouse_up_at(terminal, up_position, cx);

            assert!(
                terminal
                    .events
                    .iter()
                    .any(|event| matches!(event, InternalEvent::ProcessHyperlink(_, true))),
                "Should have ProcessHyperlink event when dragging within hyperlink bounds"
            );
        });
    }

    /// Polls the terminal content until `expected` appears, or panics after ~1s.
    /// The PTY IO thread writes into the terminal grid independently of the
    /// GPUI executor, so we need a real-time polling loop to synchronize.
    async fn assert_content_eventually(
        terminal: &Entity<Terminal>,
        expected: &str,
        cx: &mut TestAppContext,
    ) {
        let mut content = String::new();
        for _ in 0..100 {
            content = terminal.update(cx, |term, _| term.get_content());
            if content.contains(expected) {
                return;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        panic!("Expected terminal content to contain {expected:?}, got: {content}");
    }

    #[cfg(unix)]
    async fn assert_foreground_process_command_eventually(
        terminal: &Entity<Terminal>,
        expected: &str,
        cx: &mut TestAppContext,
    ) {
        let mut command_name = None;
        for _ in 0..100 {
            terminal.update(cx, |terminal, _| {
                if let TerminalType::Pty { info, .. } = &terminal.terminal_type {
                    info.load_for_test();
                }
            });
            command_name =
                terminal.update(cx, |terminal, _| terminal.foreground_process_command_name());
            if command_name.as_deref() == Some(expected) {
                return;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        let process_info = terminal.update(cx, |terminal, _| match &terminal.terminal_type {
            TerminalType::Pty { info, .. } => format!(
                "pid={:?}, fallback_pid={:?}, has_current_info={}",
                info.pid(),
                info.pid_getter().fallback_pid(),
                info.current.read().is_some()
            ),
            TerminalType::DisplayOnly => "display-only".to_string(),
        });
        panic!(
            "Expected foreground process command name to be {expected:?}, got {command_name:?}; process info: {process_info:?}"
        );
    }

    /// Test that kill_active_task properly terminates both the foreground process
    /// and the shell, allowing wait_for_completed_task to complete and output to be captured.
    #[cfg(unix)]
    #[gpui::test]
    async fn test_kill_active_task_completes_and_captures_output(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        // Run a command that prints output then sleeps for a long time
        // The echo ensures we have output to capture before killing
        let (terminal, completion_rx) =
            build_test_terminal(cx, "echo", &["test_output_before_kill; sleep 60"]).await;

        assert_content_eventually(&terminal, "test_output_before_kill", cx).await;

        // Kill the active task
        terminal.update(cx, |term, _cx| {
            term.kill_active_task();
        });

        // wait_for_completed_task should complete within a reasonable time (not hang)
        let completion_result = completion_rx.recv().await;
        assert!(
            completion_result.is_ok(),
            "wait_for_completed_task should complete after kill_active_task, but it timed out"
        );

        // The exit status should indicate the process was killed (not a clean exit)
        let exit_status = completion_result.unwrap();
        assert!(
            exit_status.is_some(),
            "Should have received an exit status after killing"
        );

        // Verify that output captured before killing is still available
        let content = terminal.update(cx, |term, _| term.get_content());
        assert!(
            content.contains("test_output_before_kill"),
            "Output from before kill should be captured, got: {content}"
        );
    }

    /// Test that kill_active_task on a task that's not running is a no-op
    #[gpui::test]
    async fn test_kill_active_task_on_completed_task_is_noop(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        // Run a command that exits immediately
        let (terminal, completion_rx) = build_test_terminal(cx, "echo", &["done"]).await;

        // Wait for the command to complete naturally
        let exit_status = completion_rx
            .recv()
            .await
            .expect("Should receive exit status");
        assert_eq!(exit_status, Some(ExitStatus::default()));

        assert_content_eventually(&terminal, "done", cx).await;

        // Now try to kill - should be a no-op since task already completed
        terminal.update(cx, |term, _cx| {
            term.kill_active_task();
        });

        // Content should still be there
        let content = terminal.update(cx, |term, _| term.get_content());
        assert!(
            content.contains("done"),
            "Output should still be present after no-op kill, got: {content}"
        );
    }

    mod perf {
        use super::super::*;
        use gpui::{
            Entity, ScrollDelta, ScrollWheelEvent, TestAppContext, VisualContext,
            VisualTestContext, point,
        };
        use util::default;
        use util_macros::perf;

        async fn init_scroll_perf_test(
            cx: &mut TestAppContext,
        ) -> (Entity<Terminal>, &mut VisualTestContext) {
            cx.update(|cx| {
                let settings_store = settings::SettingsStore::test(cx);
                cx.set_global(settings_store);
            });

            cx.executor().allow_parking();

            let window = cx.add_empty_window();
            let builder = window
                .update(|window, cx| {
                    let settings = TerminalSettings::get_global(cx);
                    let test_path_hyperlink_timeout_ms = 100;
                    TerminalBuilder::new(
                        None,
                        None,
                        task::Shell::System,
                        HashMap::default(),
                        SettingsCursorShape::default(),
                        AlternateScroll::On,
                        None,
                        settings.path_hyperlink_regexes.clone(),
                        test_path_hyperlink_timeout_ms,
                        false,
                        window.window_handle().window_id().as_u64(),
                        None,
                        cx,
                        vec![],
                        PathStyle::local(),
                    )
                })
                .await
                .unwrap();
            let terminal = window.new(|cx| builder.subscribe(cx));

            terminal.update(window, |term, cx| {
                term.write_output("long line ".repeat(1000).as_bytes(), cx);
            });

            (terminal, window)
        }

        #[perf]
        #[gpui::test]
        async fn scroll_long_line_benchmark(cx: &mut TestAppContext) {
            let (terminal, window) = init_scroll_perf_test(cx).await;
            let wobble = point(FIND_HYPERLINK_THROTTLE_PX, px(0.0));
            let mut scroll_by = |lines: i32| {
                window.update_window_entity(&terminal, |terminal, window, cx| {
                    let bounds = terminal.last_content.terminal_bounds.bounds;
                    let center = bounds.origin + bounds.center();
                    let position = center + wobble * lines as f32;

                    terminal.mouse_move(
                        &MouseMoveEvent {
                            position,
                            ..default()
                        },
                        cx,
                    );

                    terminal.scroll_wheel(
                        &ScrollWheelEvent {
                            position,
                            delta: ScrollDelta::Lines(GpuiPoint::new(0.0, lines as f32)),
                            ..default()
                        },
                        1.0,
                    );

                    assert!(
                        terminal
                            .events
                            .iter()
                            .any(|event| matches!(event, InternalEvent::Scroll(_))),
                        "Should have Scroll event when scrolling within terminal bounds"
                    );
                    terminal.sync(window, cx);
                });
            };

            for _ in 0..20000 {
                scroll_by(1);
                scroll_by(-1);
            }
        }

        #[test]
        fn test_num_lines_float_precision() {
            let line_heights = [
                20.1f32, 16.7, 18.3, 22.9, 14.1, 15.6, 17.8, 19.4, 21.3, 23.7,
            ];
            for &line_height in &line_heights {
                for n in 1..=100 {
                    let height = n as f32 * line_height;
                    let bounds = TerminalBounds::new(
                        px(line_height),
                        px(8.0),
                        Bounds {
                            origin: GpuiPoint::default(),
                            size: Size {
                                width: px(800.0),
                                height: px(height),
                            },
                        },
                    );
                    assert_eq!(
                        bounds.num_lines(),
                        n,
                        "num_lines() should be {n} for height={height}, line_height={line_height}"
                    );
                }
            }
        }

        #[test]
        fn test_num_columns_float_precision() {
            let cell_widths = [8.1f32, 7.3, 9.7, 6.9, 10.1];
            for &cell_width in &cell_widths {
                for n in 1..=200 {
                    let width = n as f32 * cell_width;
                    let bounds = TerminalBounds::new(
                        px(20.0),
                        px(cell_width),
                        Bounds {
                            origin: GpuiPoint::default(),
                            size: Size {
                                width: px(width),
                                height: px(400.0),
                            },
                        },
                    );
                    assert_eq!(
                        bounds.num_columns(),
                        n,
                        "num_columns() should be {n} for width={width}, cell_width={cell_width}"
                    );
                }
            }
        }
    }
}
