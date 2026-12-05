mod persistence;
pub mod terminal_element;
mod terminal_completion;
mod terminal_hint_picker;
mod terminal_link_picker;
pub mod terminal_panel;
mod terminal_path_like_target;
pub mod terminal_scrollbar;

use editor::{
    Editor, EditorSettings, actions::SelectAll, blink_manager::BlinkManager,
    ui_scrollbar_settings_from_raw,
};
use fs::Fs;
use gpui::{
    A11ySubtreeBuilder, Action, AnyElement, App, ClipboardEntry, DismissEvent, Entity,
    EventEmitter, ExternalPaths, FocusHandle, Focusable, Font, KeyContext, KeyDownEvent,
    KeyUpEvent, Keystroke, MouseButton, MouseDownEvent, Pixels, Point as GpuiPoint, PromptButton,
    PromptLevel, Render, Role, ScrollWheelEvent, Styled, Subscription, SystemNotification, Task,
    TaskExt, WeakEntity, accesskit, actions, anchored, deferred, div,
};
use menu;
use persistence::TerminalDb;
use project::{Project, ProjectEntryId, search::SearchQuery};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{
    SeedQuerySetting, Settings, SettingsStore, TerminalBell, TerminalBlink, WorkingDirectory,
    update_settings_file,
};
use std::{
    any::Any,
    cmp,
    ops::Range as StdRange,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use task::TaskId;
use terminal::{
    Clear, Copy, Event, HoveredWord, KeyEventType, MaybeNavigationTarget, Modes, OpenUrls, Paste,
    PasteText, Point, Range, ScrollLineDown, ScrollLineUp, ScrollPageDown, ScrollPageUp,
    ScrollToBottom, ScrollToTop, Search, ShowCharacterPalette, TaskState, TaskStatus, Terminal,
    TerminalBounds, ToggleViMode,
    terminal_settings::{CursorShape, TerminalSettings},
};
use terminal_completion::{
    CompletionCandidate, CompletionToken, find_candidates, parse_last_word,
};
use terminal_element::TerminalElement;
use terminal_hint_picker::{TerminalHintPicker, execute_hint};
use terminal_link_picker::TerminalLinkPicker;
use terminal_panel::TerminalPanel;
use terminal_path_like_target::{hover_path_like_target, open_path_like_target};
use terminal_scrollbar::TerminalScrollHandle;
use ui::{
    ContextMenu, Divider, ScrollAxes, Scrollbars, Tooltip, WithScrollbar,
    prelude::*,
    scrollbars::{self, ScrollbarVisibility},
};
use util::ResultExt;
use workspace::{
    CloseActiveItem, DraggedSelection, DraggedTab, NewCenterTerminal, NewTerminal, Pane,
    ToolbarItemLocation, Workspace, WorkspaceId, delete_unloaded_items,
    item::{
        HighlightedText, Item, ItemEvent, SerializableItem, TabContentParams, TabTooltipContent,
    },
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};
use zed_actions::{agent::AddSelectionToThread, assistant::InlineAssist};

struct ImeState {
    marked_text: String,
    /// Selection within `marked_text`, in UTF-16 code units. The system IME
    /// treats a selection outside this string as a broken composition and
    /// then drops further keystrokes.
    selection: std::ops::Range<usize>,
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn slice_utf16(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text
        .encode_utf16()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    String::from_utf16_lossy(&units)
}

/// AccessKit's per-run `word_starts` indices are `u8`, so text runs are capped
/// at this many characters.
const MAX_A11Y_RUN_CHARS: usize = 255;

/// Plain text of the visible screen plus the cursor's byte offset, for screen
/// readers. Rows are joined with newlines.
fn accessible_screen_text(content: &terminal::Content) -> (String, usize) {
    let mut text = String::with_capacity(content.cells.len() + 16);
    let mut caret = 0;
    let mut current_line = None;
    for cell in &content.cells {
        if current_line != Some(cell.point.line) {
            if current_line.is_some() {
                text.push('\n');
            }
            current_line = Some(cell.point.line);
        }
        if cell.point == content.cursor.point {
            caret = text.len();
        }
        text.push(cell.cell.character());
    }
    let caret = caret.min(text.len());
    (text, caret)
}

/// Exposes the terminal's screen as AccessKit text runs with a caret, so screen
/// readers can review and follow the output natively.
fn push_accessible_text_runs(builder: &mut A11ySubtreeBuilder, text: &str, caret: usize) {
    let chars: Vec<char> = text.chars().collect();
    let chunk_count = chars.len().div_ceil(MAX_A11Y_RUN_CHARS).max(1);

    for chunk in 0..chunk_count {
        let start = chunk * MAX_A11Y_RUN_CHARS;
        let end = (start + MAX_A11Y_RUN_CHARS).min(chars.len());
        let chunk_chars = &chars[start..end];

        let mut node = accesskit::Node::new(accesskit::Role::TextRun);
        node.set_text_direction(accesskit::TextDirection::LeftToRight);
        node.set_value(chunk_chars.iter().collect::<String>());
        node.set_character_lengths(
            chunk_chars
                .iter()
                .map(|character| character.len_utf8() as u8)
                .collect::<Vec<u8>>(),
        );
        if chunk > 0 {
            node.set_previous_on_line(builder.synthetic_node_id(chunk as u64 - 1));
        }
        if chunk + 1 < chunk_count {
            node.set_next_on_line(builder.synthetic_node_id(chunk as u64 + 1));
        }

        let id = builder.synthetic_node_id(chunk as u64);
        builder.push_child(id, node);
    }

    let caret_chars = text
        .char_indices()
        .take_while(|(byte_index, _)| *byte_index < caret)
        .count();
    // A caret landing exactly on a chunk boundary belongs to the end of the
    // previous chunk.
    let chunk_index = if caret_chars > 0 && caret_chars.is_multiple_of(MAX_A11Y_RUN_CHARS) {
        caret_chars / MAX_A11Y_RUN_CHARS - 1
    } else {
        caret_chars / MAX_A11Y_RUN_CHARS
    };
    let position = accesskit::TextPosition {
        node: builder.synthetic_node_id(chunk_index as u64),
        character_index: caret_chars - chunk_index * MAX_A11Y_RUN_CHARS,
    };
    builder
        .parent_node()
        .set_text_selection(accesskit::TextSelection {
            anchor: position,
            focus: position,
        });
}

#[cfg(test)]
mod paste_tests {
    use super::paste_needs_confirmation;

    #[test]
    fn only_multiline_pastes_need_confirmation() {
        assert!(!paste_needs_confirmation("cargo test", true));
        assert!(paste_needs_confirmation("cargo test\n", true));
        assert!(paste_needs_confirmation("cargo test\ncargo clippy", true));
        assert!(paste_needs_confirmation("cargo test\r\ncargo fmt", true));
        assert!(!paste_needs_confirmation("cargo test\ncargo clippy", false));
        assert!(!paste_needs_confirmation("   \n  ", true));
    }
}

#[cfg(test)]
mod ime_text_tests {
    use super::{slice_utf16, utf16_len};

    #[test]
    fn slice_utf16_keeps_cjk_boundaries() {
        assert_eq!(utf16_len("你好"), 2);
        assert_eq!(slice_utf16("你好", 0, 1), "你");
        assert_eq!(slice_utf16("你好", 1, 2), "好");
        assert_eq!(slice_utf16("a你", 1, 2), "你");
    }

    #[test]
    fn slice_utf16_clips_past_the_end() {
        assert_eq!(slice_utf16("ab", 1, 8), "b");
        assert_eq!(slice_utf16("ab", 4, 6), "");
    }
}

fn viewport_line_for_point(point: Point, display_offset: usize) -> Option<usize> {
    let display_offset = i32::try_from(display_offset).unwrap_or(i32::MAX);
    let line = point.line.saturating_add(display_offset);
    if line < 0 {
        None
    } else {
        usize::try_from(line).ok()
    }
}

fn has_completion_command_modifiers(keystroke: &Keystroke) -> bool {
    keystroke.modifiers.control
        || keystroke.modifiers.alt
        || keystroke.modifiers.platform
        || keystroke.modifiers.function
}

fn is_plain_tab(keystroke: &Keystroke) -> bool {
    keystroke.key == "tab"
        && !keystroke.modifiers.shift
        && !has_completion_command_modifiers(keystroke)
}

fn is_shift_tab(keystroke: &Keystroke) -> bool {
    keystroke.key == "tab"
        && keystroke.modifiers.shift
        && !has_completion_command_modifiers(keystroke)
}

fn is_previous_completion(keystroke: &Keystroke) -> bool {
    is_shift_tab(keystroke)
        || (keystroke.key == "up" && !has_completion_command_modifiers(keystroke))
}

fn is_next_completion(keystroke: &Keystroke) -> bool {
    is_plain_tab(keystroke)
        || (keystroke.key == "down" && !has_completion_command_modifiers(keystroke))
}

fn is_accept_completion(keystroke: &Keystroke) -> bool {
    !has_completion_command_modifiers(keystroke)
        && matches!(keystroke.key.as_str(), "enter" | "right")
}

fn is_escape(keystroke: &Keystroke) -> bool {
    keystroke.key == "escape" && !has_completion_command_modifiers(keystroke)
}

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);

/// Event to transmit the scroll from the element to the view
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollTerminal(pub i32);

/// Sends the specified text directly to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendText(String);

/// Sends a keystroke sequence to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendKeystroke(String);

actions!(
    terminal,
    [
        /// Reruns the last executed task in the terminal.
        RerunTask,
        /// Scrolls to the previous shell prompt (requires OSC 133 shell integration).
        JumpToPreviousPrompt,
        /// Scrolls to the next shell prompt, or back to the bottom (requires OSC 133 shell integration).
        JumpToNextPrompt,
        /// Copies the previous command's output (requires OSC 133 shell integration).
        CopyLastCommandOutput,
        /// Selects the previous command's output (requires OSC 133 shell integration).
        SelectLastCommandOutput,
        /// Re-runs the previous command (requires OSC 133 shell integration).
        RerunLastCommand,
        /// Lists URLs, paths, hashes, UUIDs, IPs and custom regex matches on the
        /// visible screen, and lets the user act on one with the keyboard.
        ShowHints,
        /// Toggles broadcast input for the active terminal group: keystrokes
        /// accepted by any terminal in the group are relayed to its peers.
        ToggleBroadcastInput,
        /// Increases this terminal's font size without changing the global setting.
        IncreaseFontSize,
        /// Decreases this terminal's font size without changing the global setting.
        DecreaseFontSize,
        /// Restores this terminal's configured font size.
        ResetFontSize,
    ]
);

/// Renames the terminal tab.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct RenameTerminal;

/// Opens a new terminal using the named launch profile.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct NewTerminalWithProfile(pub String);

pub fn init(cx: &mut App) {
    terminal_panel::init(cx);
    terminal::color_scheme::ColorSchemeRegistry::init(cx);

    // Terry owns terminal persistence via TerminalListPanel's session file.
    // Do not register TerminalView as a workspace-serializable item — otherwise
    // center-pane Terminals are restored from the workspace DB *and* from the
    // Terry session, doubling group counts on every restart.
    // register_serializable_item::<TerminalView>(cx);

    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(TerminalView::deploy);
    })
    .detach();
}

pub struct BlockProperties {
    pub height: u8,
    pub render: Box<dyn Send + Fn(&mut BlockContext) -> AnyElement>,
}

pub struct BlockContext<'a, 'b> {
    pub window: &'a mut Window,
    pub context: &'b mut App,
    pub dimensions: TerminalBounds,
}

const MAX_COMPLETION_CANDIDATES: usize = 64;
const MAX_VISIBLE_COMPLETION_CANDIDATES: usize = 8;
const COMPLETION_MENU_GAP: f32 = 8.0;
const COMPLETION_MENU_CHROME_HEIGHT: f32 = 72.0;
const COMPLETION_MENU_ROW_HEIGHT: f32 = 28.0;
const MAX_COMPLETION_MENU_HEIGHT: f32 = 320.0;

enum CompletionState {
    Loading {
        generation: u64,
        token: CompletionToken,
        command_input: String,
        trigger: Keystroke,
    },
    Open {
        token: CompletionToken,
        current_prefix: String,
        candidates: Vec<CompletionCandidate>,
        total_matches: usize,
        selected: usize,
    },
}

struct CompletionMenuLayout {
    left: Pixels,
    top: Option<Pixels>,
    bottom: Option<Pixels>,
    max_height: Pixels,
    visible_candidates: usize,
}

fn completion_command_input(terminal: &Terminal) -> Option<String> {
    terminal.current_command_input().or_else(|| {
        if terminal.is_running_command() {
            None
        } else {
            terminal.current_line_input()
        }
    })
}

fn completion_token_is_current(
    terminal: &Terminal,
    token: &CompletionToken,
    current_prefix: &str,
) -> bool {
    completion_command_input(terminal)
        .and_then(|input| parse_last_word(&input))
        .is_some_and(|current| {
            current.directory_prefix == token.directory_prefix
                && current.file_prefix == current_prefix
                && current.quote == token.quote
        })
}

fn completion_menu_layout(
    bounds: TerminalBounds,
    cursor_line: i32,
    cursor_column: usize,
    candidate_count: usize,
) -> CompletionMenuLayout {
    let content_width = f32::from(bounds.width());
    let content_height = f32::from(bounds.height());
    let line_height = f32::from(bounds.line_height());
    let cursor_line = cursor_line.max(0) as f32;
    let cursor_top = line_height * cursor_line;
    let cursor_bottom = cursor_top + line_height;

    let preferred_rows = candidate_count
        .min(MAX_VISIBLE_COMPLETION_CANDIDATES)
        .max(1);
    let preferred_height =
        COMPLETION_MENU_CHROME_HEIGHT + COMPLETION_MENU_ROW_HEIGHT * preferred_rows as f32;
    let preferred_height = preferred_height.min(MAX_COMPLETION_MENU_HEIGHT);
    let space_below = (content_height - cursor_bottom - COMPLETION_MENU_GAP).max(0.0);
    let space_above = (cursor_top - COMPLETION_MENU_GAP).max(0.0);

    // Prefer opening below the command. When the prompt is near the bottom,
    // anchor the menu above the command line so it remains fully visible.
    let place_above = space_below < preferred_height && space_above > space_below;
    let available_height = if place_above {
        space_above
    } else {
        space_below
    };
    let rows_that_fit = ((available_height - COMPLETION_MENU_CHROME_HEIGHT)
        / COMPLETION_MENU_ROW_HEIGHT)
        .floor()
        .max(1.0) as usize;
    let visible_candidates = preferred_rows
        .min(rows_that_fit)
        .min(candidate_count.max(1));
    let estimated_height = (COMPLETION_MENU_CHROME_HEIGHT
        + COMPLETION_MENU_ROW_HEIGHT * visible_candidates as f32)
        .min(MAX_COMPLETION_MENU_HEIGHT);

    let menu_width = 460.0_f32.min(content_width);
    let left = (f32::from(bounds.cell_width()) * cursor_column as f32)
        .min((content_width - menu_width).max(0.0))
        .max(0.0);
    let max_height = estimated_height.min(available_height.max(1.0));

    let (top, bottom) = if place_above {
        (
            None,
            Some(px(
                (content_height - cursor_top + COMPLETION_MENU_GAP).max(0.0)
            )),
        )
    } else {
        (Some(px(cursor_bottom + COMPLETION_MENU_GAP)), None)
    };

    CompletionMenuLayout {
        left: px(left),
        top,
        bottom,
        max_height: px(max_height),
        visible_candidates,
    }
}

///A terminal view, maintains the PTY's file handles and communicates with the terminal
pub struct TerminalView {
    terminal: Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    focus_handle: FocusHandle,
    //Currently using iTerm bell, show bell emoji in tab until input is received
    has_bell: bool,
    /// Latest OSC 9 progress value for the tab title, if the application
    /// reported one.
    notification_progress: Option<i64>,
    context_menu: Option<(Entity<ContextMenu>, GpuiPoint<Pixels>, Subscription)>,
    cursor_shape: CursorShape,
    blink_manager: Entity<BlinkManager>,
    mode: TerminalMode,
    // Explicit override for whether workspace-specific context menu actions are shown.
    // When `None`, visibility is derived from `mode` (hidden for embedded terminals).
    show_workspace_actions: Option<bool>,
    blinking_terminal_enabled: bool,
    needs_serialize: bool,
    custom_title: Option<String>,
    hover: Option<HoverTarget>,
    hover_tooltip_update: Task<()>,
    workspace_id: Option<WorkspaceId>,
    show_breadcrumbs: bool,
    block_below_cursor: Option<Rc<BlockProperties>>,
    scroll_top: Pixels,
    scroll_handle: TerminalScrollHandle,
    ime_state: Option<ImeState>,
    /// Per-terminal font size override set by the font-zoom actions. `None`
    /// uses the configured (or theme) size.
    font_size_override: Option<Pixels>,
    /// Name of the theme used for this terminal's colors instead of the active
    /// UI theme. Set from the launch profile's `color_scheme`.
    color_scheme: Option<String>,
    /// True while `color_scheme` still mirrors `terminal.color_scheme`. Cleared
    /// when a profile, the picker, or session restore sets one explicitly, so
    /// later settings changes do not override an explicit choice.
    color_scheme_follows_settings: bool,
    /// Whether this view already asked the window for a blurred background, so
    /// the platform call only happens when the state changes.
    blur_applied: bool,
    self_handle: WeakEntity<Self>,
    rename_editor: Option<Entity<Editor>>,
    rename_editor_subscription: Option<Subscription>,
    completion: Option<CompletionState>,
    completion_task: Task<()>,
    completion_generation: u64,
    completion_consumed_key: Option<Keystroke>,
    _subscriptions: Vec<Subscription>,
    _terminal_subscriptions: Vec<Subscription>,
}

#[derive(Default, Clone)]
pub enum TerminalMode {
    #[default]
    Standalone,
    Embedded {
        max_lines_when_unfocused: Option<usize>,
    },
}

#[derive(Clone)]
pub enum ContentMode {
    Scrollable,
    Inline {
        displayed_lines: usize,
        total_lines: usize,
    },
}

impl ContentMode {
    pub fn is_limited(&self) -> bool {
        match self {
            ContentMode::Scrollable => false,
            ContentMode::Inline {
                displayed_lines,
                total_lines,
            } => displayed_lines < total_lines,
        }
    }

    pub fn is_scrollable(&self) -> bool {
        matches!(self, ContentMode::Scrollable)
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone, Eq, PartialEq))]
struct HoverTarget {
    tooltip: String,
    hovered_word: HoveredWord,
}

impl EventEmitter<Event> for TerminalView {}
impl EventEmitter<ItemEvent> for TerminalView {}
impl EventEmitter<SearchEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    ///Create a new Terminal in the current working directory or the user's home directory
    pub fn deploy(
        workspace: &mut Workspace,
        action: &NewCenterTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let local = action.local;
        let working_directory = default_working_directory(workspace, cx);
        TerminalPanel::add_center_terminal(workspace, window, cx, move |project, cx| {
            if local {
                project.create_local_terminal(cx)
            } else {
                project.create_terminal_shell(working_directory, cx)
            }
        })
        .detach_and_log_err(cx);
    }

    pub fn new(
        terminal: Entity<Terminal>,
        workspace: WeakEntity<Workspace>,
        workspace_id: Option<WorkspaceId>,
        project: WeakEntity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace_handle = workspace.clone();
        let terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, workspace, window, cx);

        let focus_handle = cx.focus_handle();
        let focus_in = cx.on_focus_in(&focus_handle, window, |terminal_view, window, cx| {
            terminal_view.focus_in(window, cx);
        });
        let focus_out = cx.on_focus_out(
            &focus_handle,
            window,
            |terminal_view, _event, window, cx| {
                terminal_view.focus_out(window, cx);
            },
        );
        let cursor_shape = TerminalSettings::get_global(cx).cursor_shape;

        let scroll_handle = TerminalScrollHandle::new(terminal.read(cx));

        // Text-matching options (word separators, vi cursor) live in the
        // emulator config, so apply them once the terminal exists.
        let text_settings = TerminalSettings::get_global(cx).clone();
        terminal.update(cx, |terminal, _| {
            terminal.apply_text_settings(&text_settings);
        });

        let blink_manager = cx.new(|cx| {
            BlinkManager::new(
                CURSOR_BLINK_INTERVAL,
                |cx| {
                    !matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::Off
                    )
                },
                cx,
            )
        });

        let subscriptions = vec![
            focus_in,
            focus_out,
            cx.observe(&blink_manager, |_, _, cx| cx.notify()),
            cx.observe_global::<SettingsStore>(Self::settings_changed),
        ];

        Self {
            terminal,
            workspace: workspace_handle,
            project,
            has_bell: false,
            notification_progress: None,
            focus_handle,
            context_menu: None,
            cursor_shape,
            blink_manager,
            blinking_terminal_enabled: false,
            hover: None,
            hover_tooltip_update: Task::ready(()),
            mode: TerminalMode::Standalone,
            show_workspace_actions: None,
            workspace_id,
            show_breadcrumbs: TerminalSettings::get_global(cx).toolbar.breadcrumbs,
            block_below_cursor: None,
            scroll_top: Pixels::ZERO,
            scroll_handle,
            needs_serialize: false,
            custom_title: None,
            ime_state: None,
            font_size_override: None,
            color_scheme: TerminalSettings::get_global(cx).color_scheme.clone(),
            color_scheme_follows_settings: true,
            blur_applied: false,
            self_handle: cx.entity().downgrade(),
            rename_editor: None,
            rename_editor_subscription: None,
            completion: None,
            completion_task: Task::ready(()),
            completion_generation: 0,
            completion_consumed_key: None,
            _subscriptions: subscriptions,
            _terminal_subscriptions: terminal_subscriptions,
        }
    }

    /// Rebinds this view after it moves to a pane in another window, so
    /// workspace-relative actions keep working.
    pub fn rebind_workspace(
        &mut self,
        workspace: WeakEntity<Workspace>,
        project: WeakEntity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = workspace.clone();
        self.project = project;
        self._terminal_subscriptions =
            subscribe_for_terminal_events(&self.terminal, workspace, window, cx);
    }

    /// Enable 'embedded' mode where the terminal displays the full content with an optional limit of lines.
    pub fn set_embedded_mode(
        &mut self,
        max_lines_when_unfocused: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.mode = TerminalMode::Embedded {
            max_lines_when_unfocused,
        };
        cx.notify();
    }

    /// Explicitly override whether workspace-specific context menu actions (e.g. creating or
    /// closing terminal tabs, inline assist) are shown.
    ///
    /// This lets hosts that aren't workspace panes (such as the agent panel) hide these
    /// actions without `terminal_view` needing to know about those hosts. When never called,
    /// visibility is derived from the terminal's `mode`.
    pub fn set_show_workspace_actions(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_workspace_actions = Some(show);
        cx.notify();
    }

    fn shows_workspace_actions(&self) -> bool {
        self.show_workspace_actions
            .unwrap_or_else(|| !matches!(self.mode, TerminalMode::Embedded { .. }))
    }

    const MAX_EMBEDDED_LINES: usize = 1_000;

    /// Returns the current `ContentMode` depending on the set `TerminalMode` and the current number of lines
    ///
    /// Note: Even in embedded mode, the terminal will fallback to scrollable when its content exceeds `MAX_EMBEDDED_LINES`
    pub fn content_mode(&self, window: &Window, cx: &App) -> ContentMode {
        match &self.mode {
            TerminalMode::Standalone => ContentMode::Scrollable,
            TerminalMode::Embedded {
                max_lines_when_unfocused,
            } => {
                let total_lines = self.terminal.read(cx).total_lines();

                if total_lines > Self::MAX_EMBEDDED_LINES {
                    ContentMode::Scrollable
                } else {
                    let mut displayed_lines = total_lines;

                    if !self.focus_handle.is_focused(window)
                        && let Some(max_lines) = max_lines_when_unfocused
                    {
                        displayed_lines = displayed_lines.min(*max_lines)
                    }

                    ContentMode::Inline {
                        displayed_lines,
                        total_lines,
                    }
                }
            }
        }
    }

    /// Sets the marked (pre-edit) text from the IME.
    ///
    /// `selection` is relative to `text`, in UTF-16 code units, matching
    /// `setMarkedText:selectedRange:`.
    pub(crate) fn set_marked_text(
        &mut self,
        text: String,
        selection: Option<StdRange<usize>>,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return self.clear_marked_text(cx);
        }
        let len = utf16_len(&text);
        let selection = selection
            .map(|range| {
                let start = range.start.min(len);
                let end = range.end.min(len).max(start);
                start..end
            })
            .unwrap_or(len..len);
        self.ime_state = Some(ImeState {
            marked_text: text,
            selection,
        });
        cx.notify();
    }

    /// Gets the current marked range (UTF-16).
    pub(crate) fn marked_text_range(&self) -> Option<StdRange<usize>> {
        self.ime_state
            .as_ref()
            .map(|state| 0..utf16_len(&state.marked_text))
    }

    /// Selection within the marked text, in UTF-16 code units.
    pub(crate) fn ime_selection(&self) -> Option<StdRange<usize>> {
        self.ime_state.as_ref().map(|state| state.selection.clone())
    }

    /// Document text for an IME query. The terminal has no backing buffer, so
    /// the only text the input system can read back is the current composition.
    /// Returning `None` makes `attributedSubstringForProposedRange` nil, and
    /// several Chinese IMEs then abandon the composition.
    pub(crate) fn ime_text_for_range(
        &self,
        range: StdRange<usize>,
        adjusted_range: &mut Option<StdRange<usize>>,
    ) -> String {
        let text = self
            .ime_state
            .as_ref()
            .map(|state| state.marked_text.as_str())
            .unwrap_or("");
        let len = utf16_len(text);
        let start = range.start.min(len);
        let end = range.end.min(len).max(start);
        if start != range.start || end != range.end {
            *adjusted_range = Some(start..end);
        }
        slice_utf16(text, start, end)
    }

    /// Clears the marked (pre-edit) text state.
    pub(crate) fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if self.ime_state.is_some() {
            self.ime_state = None;
            cx.notify();
        }
    }

    /// Commits (sends) the given text to the PTY. Called by InputHandler::replace_text_in_range.
    pub(crate) fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if !text.is_empty() {
            self.terminal.update(cx, |term, _| {
                term.input(text.to_string().into_bytes());
            });
        }
    }

    pub(crate) fn terminal_bounds(&self, cx: &App) -> TerminalBounds {
        self.terminal.read(cx).last_content().terminal_bounds
    }

    pub fn entity(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    pub fn has_bell(&self) -> bool {
        self.has_bell
    }

    pub fn custom_title(&self) -> Option<&str> {
        self.custom_title.as_deref()
    }

    pub fn set_custom_title(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        let label = label.filter(|l| !l.trim().is_empty());
        if self.custom_title != label {
            self.custom_title = label;
            self.needs_serialize = true;
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
        }
    }

    pub fn is_renaming(&self) -> bool {
        self.rename_editor.is_some()
    }

    pub fn rename_editor_is_focused(&self, window: &Window, cx: &App) -> bool {
        self.rename_editor
            .as_ref()
            .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
    }

    fn finish_renaming(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.rename_editor.take() else {
            return;
        };
        self.rename_editor_subscription = None;
        if save {
            let new_label = editor.read(cx).text(cx).trim().to_string();
            let label = if new_label.is_empty() {
                None
            } else {
                // Only set custom_title if the text differs from the terminal's dynamic title.
                // This prevents subtle layout changes when clicking away without making changes.
                let terminal_title = self.terminal.read(cx).title(true);
                if new_label == terminal_title {
                    None
                } else {
                    Some(new_label)
                }
            };
            self.set_custom_title(label, cx);
        }
        cx.notify();
        self.focus_handle.focus(window, cx);
    }

    pub fn rename_terminal(
        &mut self,
        _: &RenameTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal.read(cx).task().is_some() {
            return;
        }

        let current_label = self
            .custom_title
            .clone()
            .unwrap_or_else(|| self.terminal.read(cx).title(true));

        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        let rename_editor_subscription = cx.subscribe_in(&rename_editor, window, {
            let rename_editor = rename_editor.clone();
            move |_this, _, event, window, cx| {
                if let editor::EditorEvent::Blurred = event {
                    // Defer to let focus settle (avoids canceling during double-click).
                    let rename_editor = rename_editor.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        let still_current = this
                            .rename_editor
                            .as_ref()
                            .is_some_and(|current| current == &rename_editor);
                        if still_current && !rename_editor.focus_handle(cx).is_focused(window) {
                            this.finish_renaming(false, window, cx);
                        }
                    });
                }
            }
        });

        self.rename_editor = Some(rename_editor.clone());
        self.rename_editor_subscription = Some(rename_editor_subscription);

        rename_editor.update(cx, |editor, cx| {
            editor.set_text(current_label, window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    pub fn clear_bell(&mut self, cx: &mut Context<TerminalView>) {
        self.has_bell = false;
        cx.emit(Event::Wakeup);
    }

    pub fn deploy_context_menu(
        &mut self,
        position: GpuiPoint<Pixels>,
        has_selection: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let assistant_enabled = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<TerminalPanel>(cx))
            .is_some_and(|terminal_panel| terminal_panel.read(cx).assistant_enabled());
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            menu.context(self.focus_handle.clone())
                .when(self.shows_workspace_actions(), |menu| {
                    menu.action(i18n::t("new_terminal"), Box::new(NewTerminal::default()))
                        .action(
                            i18n::t("new_center_terminal"),
                            Box::new(NewCenterTerminal::default()),
                        )
                        .separator()
                })
                .action(i18n::t("copy"), Box::new(Copy))
                .when(
                    !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| {
                        menu.action(i18n::t("paste"), Box::new(Paste))
                            .action(i18n::t("paste_text"), Box::new(PasteText))
                    },
                )
                .action(i18n::t("select_all"), Box::new(SelectAll))
                .when(
                    !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| {
                        menu.action(i18n::t("clear"), Box::new(Clear))
                            .separator()
                            .action(
                                i18n::t("select_last_command_output"),
                                Box::new(SelectLastCommandOutput),
                            )
                            .action(i18n::t("rerun_last_command"), Box::new(RerunLastCommand))
                    },
                )
                .when(
                    assistant_enabled && !matches!(self.mode, TerminalMode::Embedded { .. }),
                    |menu| {
                        menu.separator()
                            .action(i18n::t("inline_assist"), Box::new(InlineAssist::default()))
                            .when(has_selection && self.shows_workspace_actions(), |menu| {
                                menu.action(
                                    i18n::t("add_to_agent_thread"),
                                    Box::new(AddSelectionToThread),
                                )
                            })
                    },
                )
                .when(self.shows_workspace_actions(), |menu| {
                    menu.separator().action(
                        i18n::t("close_terminal_tab"),
                        Box::new(CloseActiveItem {
                            save_intent: None,
                            close_pinned: true,
                        }),
                    )
                })
        });

        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this.context_menu.as_ref().is_some_and(|context_menu| {
                    context_menu.0.focus_handle(cx).contains_focused(window, cx)
                }) {
                    cx.focus_self(window);
                }
                this.context_menu.take();
                cx.notify();
            },
        );

        self.context_menu = Some((context_menu, position, subscription));
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        let settings = TerminalSettings::get_global(cx).clone();
        let breadcrumb_visibility_changed = self.show_breadcrumbs != settings.toolbar.breadcrumbs;
        self.show_breadcrumbs = settings.toolbar.breadcrumbs;

        if self.color_scheme_follows_settings && self.color_scheme != settings.color_scheme {
            self.color_scheme = settings.color_scheme.clone();
        }

        let should_blink = match settings.blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };
        let new_cursor_shape = settings.cursor_shape;
        let old_cursor_shape = self.cursor_shape;
        if old_cursor_shape != new_cursor_shape {
            self.cursor_shape = new_cursor_shape;
            self.terminal.update(cx, |term, _| {
                term.set_cursor_shape(self.cursor_shape);
            });
        }

        self.terminal.update(cx, |term, _| {
            term.apply_graphics_settings(&settings);
            term.apply_text_settings(&settings);
        });

        self.blink_manager.update(
            cx,
            if should_blink {
                BlinkManager::enable
            } else {
                BlinkManager::disable
            },
        );

        if breadcrumb_visibility_changed {
            cx.emit(ItemEvent::UpdateBreadcrumbs);
        }
        cx.notify();
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .terminal
            .read(cx)
            .last_content
            .mode
            .contains(Modes::ALT_SCREEN)
        {
            self.terminal.update(cx, |term, cx| {
                term.try_keystroke(
                    &Keystroke::parse("ctrl-cmd-space").unwrap(),
                    TerminalSettings::get_global(cx).option_as_meta,
                )
            });
        } else {
            window.show_character_palette();
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.select_all());
        cx.notify();
    }

    fn rerun_task(&mut self, _: &RerunTask, window: &mut Window, cx: &mut Context<Self>) {
        let task = self
            .terminal
            .read(cx)
            .task()
            .map(|task| terminal_rerun_override(&task.spawned_task.id))
            .unwrap_or_default();
        window.dispatch_action(Box::new(task), cx);
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_top = px(0.);
        self.terminal.update(cx, |term, _| term.clear());
        cx.notify();
    }

    fn max_scroll_top(&self, cx: &App) -> Pixels {
        let terminal = self.terminal.read(cx);

        let Some(block) = self.block_below_cursor.as_ref() else {
            return Pixels::ZERO;
        };

        let line_height = terminal.last_content().terminal_bounds.line_height;
        let viewport_lines = terminal.viewport_lines();
        let cursor_line = viewport_line_for_point(
            terminal.last_content.cursor.point,
            terminal.last_content.display_offset,
        )
        .unwrap_or_default();
        let max_scroll_top_in_lines =
            (block.height as usize).saturating_sub(viewport_lines.saturating_sub(cursor_line + 1));

        max_scroll_top_in_lines as f32 * line_height
    }

    fn scroll_wheel(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let terminal_content = self.terminal.read(cx).last_content();

        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let line_height = terminal_content.terminal_bounds.line_height;
            let y_delta = event.delta.pixel_delta(line_height).y;
            if y_delta < Pixels::ZERO || self.scroll_top > Pixels::ZERO {
                self.scroll_top = cmp::max(
                    Pixels::ZERO,
                    cmp::min(self.scroll_top - y_delta, self.max_scroll_top(cx)),
                );
                cx.notify();
                return;
            }
        }
        self.terminal.update(cx, |term, cx| {
            term.scroll_wheel(
                event,
                TerminalSettings::get_global(cx).scroll_multiplier.max(0.01),
            )
        });
    }

    fn is_alt_screen(&self, cx: &App) -> bool {
        self.terminal
            .read(cx)
            .last_content
            .mode
            .contains(Modes::ALT_SCREEN)
    }

    fn scroll_line_up(&mut self, _: &ScrollLineUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some()
            && terminal_content.display_offset == 0
            && self.scroll_top > Pixels::ZERO
        {
            let line_height = terminal_content.terminal_bounds.line_height;
            self.scroll_top = cmp::max(self.scroll_top - line_height, Pixels::ZERO);
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_up());
        cx.notify();
    }

    fn scroll_line_down(&mut self, _: &ScrollLineDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let max_scroll_top = self.max_scroll_top(cx);
            if self.scroll_top < max_scroll_top {
                let line_height = terminal_content.terminal_bounds.line_height;
                self.scroll_top = cmp::min(self.scroll_top + line_height, max_scroll_top);
            }
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_down());
        cx.notify();
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        if self.scroll_top == Pixels::ZERO {
            self.terminal.update(cx, |term, _| term.scroll_page_up());
        } else {
            let line_height = self
                .terminal
                .read(cx)
                .last_content
                .terminal_bounds
                .line_height();
            let visible_block_lines = (self.scroll_top / line_height) as usize;
            let viewport_lines = self.terminal.read(cx).viewport_lines();
            let visible_content_lines = viewport_lines - visible_block_lines;

            if visible_block_lines >= viewport_lines {
                self.scroll_top = ((visible_block_lines - viewport_lines) as f32) * line_height;
            } else {
                self.scroll_top = px(0.);
                self.terminal
                    .update(cx, |term, _| term.scroll_up_by(visible_content_lines));
            }
        }
        cx.notify();
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_page_down());
        let terminal = self.terminal.read(cx);
        if terminal.last_content().display_offset < terminal.viewport_lines() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_to_top());
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, _: &ScrollToBottom, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_to_bottom());
        if self.block_below_cursor.is_some() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    /// The per-terminal font size set by the zoom actions, if any.
    pub fn font_size_override(&self) -> Option<Pixels> {
        self.font_size_override
    }

    /// Restores or clears the per-terminal font size (used when rehydrating a
    /// session so a zoomed terminal keeps its size across restarts).
    pub fn set_font_size_override(&mut self, size: Option<Pixels>, cx: &mut Context<Self>) {
        if self.font_size_override == size {
            return;
        }
        self.font_size_override = size;
        cx.notify();
    }

    /// The theme name used for this terminal's colors, if a profile overrode
    /// it.
    pub fn color_scheme(&self) -> Option<&str> {
        self.color_scheme.as_deref()
    }

    /// Overrides the theme used for this terminal's colors. `None` follows the
    /// active UI theme.
    pub fn set_color_scheme(&mut self, color_scheme: Option<String>, cx: &mut Context<Self>) {
        self.color_scheme_follows_settings = false;
        if self.color_scheme == color_scheme {
            return;
        }
        self.color_scheme = color_scheme;
        cx.notify();
    }

    /// The theme this terminal renders with: a terminal color scheme when the
    /// name matches one, otherwise the named UI theme, otherwise the active UI
    /// theme. Terminal color schemes only override terminal colors, so the
    /// surrounding UI keeps the user's theme.
    pub fn theme(&self, cx: &App) -> Arc<theme::Theme> {
        if let Some(name) = &self.color_scheme {
            if let Some(scheme) = terminal::color_scheme::ColorSchemeRegistry::try_global(cx)
                .and_then(|registry| registry.get(name))
            {
                return Arc::new(scheme.to_theme(cx.theme()));
            }
            if let Ok(theme) = theme::ThemeRegistry::global(cx).get(name) {
                return theme;
            }
        }
        cx.theme().clone()
    }

    /// The font size this terminal would use without a per-terminal zoom.
    fn base_font_size(&self, cx: &App) -> Pixels {
        let theme_settings = theme_settings::ThemeSettings::get_global(cx);
        let buffer_font_size = theme_settings.buffer_font_size(cx);
        match &self.mode {
            TerminalMode::Embedded { .. } => buffer_font_size,
            TerminalMode::Standalone => TerminalSettings::get_global(cx)
                .font_size
                .map_or(buffer_font_size, |size| {
                    theme_settings::adjusted_font_size(size, cx)
                }),
        }
    }

    fn zoom_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        const MIN_FONT_SIZE: f32 = 4.0;
        const MAX_FONT_SIZE: f32 = 72.0;

        let base = self
            .font_size_override
            .unwrap_or_else(|| self.base_font_size(cx));
        let size = (f32::from(base) + delta).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        self.font_size_override = Some(px(size));
        cx.notify();
    }

    fn increase_font_size(&mut self, _: &IncreaseFontSize, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_font_size(1.0, cx);
    }

    fn decrease_font_size(&mut self, _: &DecreaseFontSize, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_font_size(-1.0, cx);
    }

    fn reset_font_size(&mut self, _: &ResetFontSize, _: &mut Window, cx: &mut Context<Self>) {
        if self.font_size_override.take().is_some() {
            cx.notify();
        }
    }

    fn jump_to_previous_prompt(
        &mut self,
        _: &JumpToPreviousPrompt,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let jumped = self
            .terminal
            .update(cx, |term, _| term.jump_to_previous_prompt());
        if jumped {
            cx.notify();
        }
    }

    fn jump_to_next_prompt(
        &mut self,
        _: &JumpToNextPrompt,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }

        let jumped = self
            .terminal
            .update(cx, |term, _| term.jump_to_next_prompt());
        if jumped {
            cx.notify();
        }
    }

    fn copy_last_command_output(
        &mut self,
        _: &CopyLastCommandOutput,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal
            .update(cx, |term, cx| term.copy_last_command_output(cx));
    }

    fn select_last_command_output(
        &mut self,
        _: &SelectLastCommandOutput,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }
        if self
            .terminal
            .update(cx, |term, _| term.select_last_command_output())
        {
            cx.notify();
        }
    }

    fn rerun_last_command(&mut self, _: &RerunLastCommand, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_alt_screen(cx) {
            cx.propagate();
            return;
        }
        if self
            .terminal
            .update(cx, |term, _| term.rerun_last_command())
        {
            cx.notify();
        }
    }

    fn toggle_vi_mode(&mut self, _: &ToggleViMode, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.toggle_vi_mode());
        cx.notify();
    }

    /// Opens a picker listing generic hints visible in the terminal.
    fn show_hints(&mut self, _: &ShowHints, window: &mut Window, cx: &mut Context<Self>) {
        let rules = TerminalSettings::get_global(cx).hints.clone();
        let hints = self.terminal.read(cx).visible_hints(&rules);
        if hints.is_empty() {
            return;
        }
        if let [hint] = hints.as_slice() {
            execute_hint(&self.terminal, hint, cx);
            return;
        }

        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let terminal = self.terminal.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TerminalHintPicker::new(terminal.clone(), hints, window, cx)
            });
        });
    }

    /// Opens a picker listing every hyperlink visible in the terminal.
    fn open_urls(&mut self, _: &OpenUrls, window: &mut Window, cx: &mut Context<Self>) {
        let links = self
            .terminal
            .update(cx, |term, _| term.visible_hyperlinks());
        if links.is_empty() {
            return;
        }
        if links.len() == 1 {
            let (text, is_url) = links.into_iter().next().unwrap();
            self.terminal
                .update(cx, |term, cx| term.open_link(&text, is_url, cx));
            return;
        }

        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let terminal = self.terminal.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                TerminalLinkPicker::new(terminal.clone(), links, window, cx)
            });
        });
    }

    pub fn should_show_cursor(&self, focused: bool, cx: &mut Context<Self>) -> bool {
        // Hide cursor when in embedded mode and not focused (read-only output like Agent panel)
        if let TerminalMode::Embedded { .. } = &self.mode {
            if !focused {
                return false;
            }
        }

        // For Standalone mode: always show cursor when not focused or in special modes
        if !focused
            || self
                .terminal
                .read(cx)
                .last_content
                .mode
                .contains(Modes::ALT_SCREEN)
        {
            return true;
        }

        // When focused, check blinking settings and blink manager state
        match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => true,
            TerminalBlink::TerminalControlled => {
                !self.blinking_terminal_enabled || self.blink_manager.read(cx).visible()
            }
            TerminalBlink::On => self.blink_manager.read(cx).visible(),
        }
    }

    pub fn pause_cursor_blinking(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
    }

    pub fn terminal(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    /// The latest `OSC 9` progress value reported by the application, if any.
    /// `-1` means indeterminate progress.
    pub fn notification_progress(&self) -> Option<i64> {
        self.notification_progress
    }

    pub fn set_block_below_cursor(
        &mut self,
        block: BlockProperties,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.block_below_cursor = Some(Rc::new(block));
        self.scroll_to_bottom(&ScrollToBottom, window, cx);
        cx.notify();
    }

    pub fn clear_block_below_cursor(&mut self, cx: &mut Context<Self>) {
        self.block_below_cursor = None;
        self.scroll_top = Pixels::ZERO;
        cx.notify();
    }

    ///Attempt to paste the clipboard into the terminal
    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| term.copy(None));
        cx.notify();
    }

    /// Specific handler for the [`editor::actions::Copy`] action in order for
    /// the `Edit > Copy` menu item to not be disabled, as the app expects a
    /// handler for this action in order to enable/disable the menu item.
    fn editor_copy(
        &mut self,
        _: &editor::actions::Copy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.copy(&Copy, window, cx);
    }

    ///Attempt to paste the clipboard into the terminal
    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        match clipboard.entries().first() {
            Some(ClipboardEntry::Image(image)) if !image.bytes.is_empty() => {
                self.forward_ctrl_v(cx);
            }
            Some(ClipboardEntry::ExternalPaths(paths)) => {
                self.add_paths_to_terminal(paths.paths(), window, cx);
            }
            _ => {
                if let Some(text) = clipboard.text() {
                    self.paste_text_with_confirmation(text, window, cx);
                }
            }
        }
    }

    fn paste_text_with_confirmation(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let confirm = TerminalSettings::get_global(cx).confirm_multiline_paste;
        if !paste_needs_confirmation(&text, confirm) {
            self.terminal
                .update(cx, |terminal, _cx| terminal.paste(&text));
            return;
        }

        let answer = window.prompt(
            PromptLevel::Warning,
            &i18n::t("paste_multiline_title"),
            Some(&i18n::t("paste_multiline_detail")),
            &[
                PromptButton::ok(i18n::t_str("paste")),
                PromptButton::new(i18n::t_str("paste_and_dont_ask")),
                PromptButton::cancel(i18n::t_str("cancel")),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let Ok(choice) = answer.await else {
                return;
            };
            if choice > 1 {
                return;
            }
            // Index 1 is "Paste and Don't Ask Again": persist the choice so later
            // multi-line pastes go straight through. Settings → Terminal can turn
            // the prompt back on.
            if choice == 1 {
                cx.update(|cx| {
                    update_settings_file(<dyn Fs>::global(cx), cx, |content, _| {
                        content
                            .terminal
                            .get_or_insert_default()
                            .confirm_multiline_paste = Some(false);
                    });
                });
            }
            this.update(cx, |this, cx| {
                this.terminal
                    .update(cx, |terminal, _cx| terminal.paste(&text));
            })
            .ok();
        })
        .detach();
    }

    /// Specific handler for the [`editor::actions::Paste`] action in order for
    /// the `Edit > Paste` menu item to not be disabled, as the app expects a
    /// handler for this action in order to enable/disable the menu item.
    fn editor_paste(
        &mut self,
        _: &editor::actions::Paste,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.paste(&Paste, window, cx);
    }

    ///Attempt to paste the clipboard text into the terminal
    fn paste_text(&mut self, _: &PasteText, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        if let Some(text) = clipboard.text() {
            self.paste_text_with_confirmation(text, window, cx);
        }
    }

    /// Emits a raw Ctrl+V so TUI agents can read the OS clipboard directly
    /// and attach images using their native workflows.
    fn forward_ctrl_v(&self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| {
            term.input(vec![0x16]);
        });
    }

    pub fn add_paths_to_terminal(&self, paths: &[PathBuf], window: &mut Window, cx: &mut App) {
        let mut text = paths
            .iter()
            .filter_map(|path| Some(format!(" {}", shlex::try_quote(path.to_str()?).ok()?)))
            .collect::<String>();
        text.push(' ');
        window.focus(&self.focus_handle(cx), cx);
        self.terminal.update(cx, |terminal, _| {
            terminal.paste(&text);
        });
    }

    fn send_text(&mut self, text: &SendText, _: &mut Window, cx: &mut Context<Self>) {
        self.clear_bell(cx);
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
        self.terminal.update(cx, |term, _| {
            term.input(text.0.to_string().into_bytes());
        });
    }

    fn send_keystroke(&mut self, text: &SendKeystroke, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(keystroke) = Keystroke::parse(&text.0).log_err() {
            self.clear_bell(cx);
            self.blink_manager.update(cx, BlinkManager::pause_blinking);
            // Enter, Escape and the arrow keys are keymap actions in the
            // terminal. Route them through the completion menu first so they
            // do not reach the shell while a candidate is selected.
            if self.handle_completion_key_down(&keystroke, cx) {
                self.completion_consumed_key = Some(keystroke);
                return;
            }
            self.process_keystroke(&keystroke, cx);
        }
    }

    fn dispatch_context(&self, cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults();
        dispatch_context.add("Terminal");

        if self.terminal.read(cx).vi_mode_enabled() {
            dispatch_context.add("vi_mode");
        }

        let mode = self.terminal.read(cx).last_content.mode;
        dispatch_context.set(
            "screen",
            if mode.contains(Modes::ALT_SCREEN) {
                "alt"
            } else {
                "normal"
            },
        );

        if mode.contains(Modes::APP_CURSOR) {
            dispatch_context.add("DECCKM");
        }
        if mode.contains(Modes::APP_KEYPAD) {
            dispatch_context.add("DECPAM");
        } else {
            dispatch_context.add("DECPNM");
        }
        if mode.contains(Modes::SHOW_CURSOR) {
            dispatch_context.add("DECTCEM");
        }
        if mode.contains(Modes::LINE_WRAP) {
            dispatch_context.add("DECAWM");
        }
        if mode.contains(Modes::ORIGIN) {
            dispatch_context.add("DECOM");
        }
        if mode.contains(Modes::INSERT) {
            dispatch_context.add("IRM");
        }
        //LNM is apparently the name for this. https://vt100.net/docs/vt510-rm/LNM.html
        if mode.contains(Modes::LINE_FEED_NEW_LINE) {
            dispatch_context.add("LNM");
        }
        if mode.contains(Modes::FOCUS_IN_OUT) {
            dispatch_context.add("report_focus");
        }
        if mode.contains(Modes::ALTERNATE_SCROLL) {
            dispatch_context.add("alternate_scroll");
        }
        if mode.contains(Modes::BRACKETED_PASTE) {
            dispatch_context.add("bracketed_paste");
        }
        if mode.intersects(Modes::MOUSE_MODE) {
            dispatch_context.add("any_mouse_reporting");
        }
        {
            let mouse_reporting = if mode.contains(Modes::MOUSE_REPORT_CLICK) {
                "click"
            } else if mode.contains(Modes::MOUSE_DRAG) {
                "drag"
            } else if mode.contains(Modes::MOUSE_MOTION) {
                "motion"
            } else {
                "off"
            };
            dispatch_context.set("mouse_reporting", mouse_reporting);
        }
        {
            let format = if mode.contains(Modes::SGR_MOUSE) {
                "sgr"
            } else if mode.contains(Modes::UTF8_MOUSE) {
                "utf8"
            } else {
                "normal"
            };
            dispatch_context.set("mouse_format", format);
        };

        if self.terminal.read(cx).last_content.selection.is_some() {
            dispatch_context.add("selection");
        }

        dispatch_context
    }

    fn set_terminal(
        &mut self,
        terminal: Entity<Terminal>,
        window: &mut Window,
        cx: &mut Context<TerminalView>,
    ) {
        self._terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, self.workspace.clone(), window, cx);
        self.terminal = terminal;
    }

    fn rerun_button(task: &TaskState) -> Option<IconButton> {
        if !task.spawned_task.show_rerun {
            return None;
        }

        let task_id = task.spawned_task.id.clone();
        Some(
            IconButton::new("rerun-icon", IconName::Rerun)
                .icon_size(IconSize::Small)
                .size(ButtonSize::Compact)
                .icon_color(Color::Default)
                .shape(ui::IconButtonShape::Square)
                .tooltip(move |_window, cx| Tooltip::for_action("Rerun task", &RerunTask, cx))
                .on_click(move |_, window, cx| {
                    window.dispatch_action(Box::new(terminal_rerun_override(&task_id)), cx);
                }),
        )
    }
}

fn terminal_rerun_override(task: &TaskId) -> zed_actions::Rerun {
    zed_actions::Rerun {
        task_id: Some(task.0.clone()),
        allow_concurrent_runs: Some(true),
        use_new_terminal: Some(false),
        reevaluate_context: false,
    }
}

fn subscribe_for_terminal_events(
    terminal: &Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<TerminalView>,
) -> Vec<Subscription> {
    let terminal_subscription = cx.observe(terminal, |_, _, cx| cx.notify());
    let mut previous_cwd = None;
    let terminal_events_subscription = cx.subscribe_in(
        terminal,
        window,
        move |terminal_view, terminal, event, window, cx| {
            let current_cwd = terminal.read(cx).working_directory();
            if current_cwd != previous_cwd {
                previous_cwd = current_cwd;
                terminal_view.needs_serialize = true;
            }

            match event {
                Event::Wakeup => {
                    cx.notify();
                    window.invalidate_character_coordinates();
                    cx.emit(Event::Wakeup);
                    cx.emit(ItemEvent::UpdateTab);
                    cx.emit(SearchEvent::MatchesInvalidated);
                }

                Event::Bell => {
                    terminal_view.has_bell = true;
                    if let TerminalBell::System = TerminalSettings::get_global(cx).bell {
                        window.play_system_bell();
                    }
                    cx.emit(Event::Wakeup);
                }

                Event::ResizeWindow { columns, rows } => {
                    let (columns, rows) = (*columns, *rows);
                    if columns == 0 || rows == 0 {
                        return;
                    }
                    let bounds = terminal.read(cx).last_content.terminal_bounds;
                    if columns == bounds.num_columns() && rows == bounds.num_lines() {
                        return;
                    }
                    let current = window.viewport_size();
                    let chrome_width = if current.width > bounds.bounds.size.width {
                        current.width - bounds.bounds.size.width
                    } else {
                        px(0.0)
                    };
                    let chrome_height = if current.height > bounds.bounds.size.height {
                        current.height - bounds.bounds.size.height
                    } else {
                        px(0.0)
                    };
                    let target = gpui::size(
                        bounds.cell_width * columns as f32 + chrome_width,
                        bounds.line_height * rows as f32 + chrome_height,
                    );
                    if (current.width - target.width).abs() > px(1.0)
                        || (current.height - target.height).abs() > px(1.0)
                    {
                        window.resize(target);
                    }
                }

                Event::Notification(title, body, progress) => {
                    terminal_view.notification_progress = *progress;
                    if progress.is_some() {
                        cx.emit(ItemEvent::UpdateTab);
                        cx.notify();
                    }
                    let title = title
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .unwrap_or("")
                        .to_owned();
                    let body = body
                        .as_deref()
                        .filter(|b| !b.is_empty())
                        .unwrap_or("")
                        .to_owned();
                    if !title.is_empty() || !body.is_empty() {
                        // macOS refuses an empty body; kitty falls back to
                        // using the body as the title, mirror that here.
                        let (title, body) = if title.is_empty() {
                            (body, String::new())
                        } else {
                            (title, body)
                        };
                        cx.show_system_notification(SystemNotification {
                            tag: "terminal-notification".into(),
                            title: title.into(),
                            body: body.into(),
                            actions: Vec::new(),
                        });
                    }
                }

                Event::BlinkChanged(blinking) => {
                    terminal_view.blinking_terminal_enabled = *blinking;

                    // If in terminal-controlled mode and focused, update blink manager
                    if matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::TerminalControlled
                    ) && terminal_view.focus_handle.is_focused(window)
                    {
                        terminal_view.blink_manager.update(cx, |manager, cx| {
                            if *blinking {
                                manager.enable(cx);
                            } else {
                                manager.disable(cx);
                            }
                        });
                    }
                }

                Event::TitleChanged => {
                    cx.emit(ItemEvent::UpdateTab);
                }

                Event::NewNavigationTarget(maybe_navigation_target) => {
                    match maybe_navigation_target
                        .as_ref()
                        .zip(terminal.read(cx).last_content.last_hovered_word.as_ref())
                    {
                        Some((MaybeNavigationTarget::Url(url), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                terminal_view.hover = Some(HoverTarget {
                                    tooltip: url.clone(),
                                    hovered_word: hovered_word.clone(),
                                });
                                terminal_view.hover_tooltip_update = Task::ready(());
                                cx.notify();
                            }
                        }
                        Some((MaybeNavigationTarget::PathLike(path_like_target), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                terminal_view.hover = None;
                                terminal_view.hover_tooltip_update = hover_path_like_target(
                                    &workspace,
                                    hovered_word.clone(),
                                    path_like_target,
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                        None => {
                            terminal_view.hover = None;
                            terminal_view.hover_tooltip_update = Task::ready(());
                            cx.notify();
                        }
                    }
                }

                Event::Open(maybe_navigation_target) => match maybe_navigation_target {
                    MaybeNavigationTarget::Url(url) => cx.open_url(url),
                    MaybeNavigationTarget::PathLike(path_like_target) => open_path_like_target(
                        &workspace,
                        terminal_view,
                        path_like_target,
                        window,
                        cx,
                    ),
                },
                Event::BreadcrumbsChanged => cx.emit(ItemEvent::UpdateBreadcrumbs),
                Event::CloseTerminal => cx.emit(ItemEvent::CloseItem),
                Event::SelectionsChanged => {
                    window.invalidate_character_coordinates();
                    cx.emit(SearchEvent::ActiveMatchChanged)
                }
                Event::CwdChanged => {
                    // The `previous_cwd` comparison at the top of this handler
                    // already marks the terminal for re-serialization; refresh
                    // anything that surfaces the directory (e.g. tab title).
                    cx.emit(ItemEvent::UpdateTab);
                }
                Event::CommandStarted => {
                    // Clear the previous exit status while the new command runs.
                    terminal_view.notification_progress = None;
                    cx.emit(ItemEvent::UpdateTab);
                    cx.notify();
                }
                Event::LastCommandFinished(code) => {
                    terminal_view.notification_progress = None;
                    // Refresh exit-code surfaces (status bar) and the tab.
                    cx.emit(ItemEvent::UpdateTab);
                    cx.notify();

                    // Only notify when the user is not already looking at this
                    // terminal; otherwise the notification is pure noise.
                    let settings = TerminalSettings::get_global(cx);
                    if settings.notify_on_command_finish
                        && (!window.is_window_active()
                            || !terminal_view.focus_handle.is_focused(window))
                    {
                        let title = terminal_view
                            .custom_title
                            .as_deref()
                            .filter(|title| !title.trim().is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| terminal.read(cx).title(false))
                            .trim()
                            .to_string();
                        let title = if title.is_empty() {
                            i18n::t("terminal")
                        } else {
                            title
                        };
                        let body = match code {
                            Some(0) => i18n::t("command_finished"),
                            Some(code) => {
                                i18n::t("command_failed").replace("{code}", &code.to_string())
                            }
                            None => i18n::t("command_finished"),
                        };
                        cx.show_system_notification(SystemNotification {
                            tag: "terminal-command-finished".into(),
                            title: title.into(),
                            body: body.into(),
                            actions: Vec::new(),
                        });
                    }
                }
                Event::UserInput(..) => {
                    // Broadcast relay is handled by the terminal list panel's
                    // subscription to this view; nothing to do here.
                }
            }
        },
    );
    vec![terminal_subscription, terminal_events_subscription]
}

/// Whether a paste should ask for confirmation before reaching the shell.
/// Single-line pastes are safe; multi-line pastes can execute commands as soon
/// as they contain a newline.
fn paste_needs_confirmation(text: &str, confirm_multiline_paste: bool) -> bool {
    confirm_multiline_paste
        && !text.trim().is_empty()
        && (text.contains('\n') || text.contains('\r'))
}

fn regex_search_for_query(query: &SearchQuery) -> Option<Search> {
    let str = query.as_str();
    let pattern = if query.is_regex() {
        if str == "." {
            return None;
        }
        if query.whole_word() {
            format!(r"\b(?:{str})\b")
        } else {
            str.to_string()
        }
    } else {
        let escaped = regex::escape(str);
        if query.whole_word() {
            format!(r"\b(?:{escaped})\b")
        } else {
            escaped
        }
    };
    Search::with_case_sensitivity(&pattern, query.case_sensitive())
}

#[derive(Default)]
struct TerminalScrollbarSettingsWrapper;

impl ScrollbarVisibility for TerminalScrollbarSettingsWrapper {
    fn visibility(&self, cx: &App) -> scrollbars::ShowScrollbar {
        TerminalSettings::get_global(cx)
            .scrollbar
            .show
            .map(ui_scrollbar_settings_from_raw)
            .unwrap_or_else(|| EditorSettings::get_global(cx).scrollbar.show)
    }
}

impl TerminalView {
    fn handle_completion_key_down(
        &mut self,
        keystroke: &Keystroke,
        cx: &mut Context<Self>,
    ) -> bool {
        let next_candidate = is_next_completion(keystroke);
        let previous_candidate = is_previous_completion(keystroke);

        if let Some(CompletionState::Loading { .. }) = self.completion.as_mut()
            && (next_candidate || previous_candidate)
        {
            return true;
        }
        if let Some(CompletionState::Open {
            candidates,
            selected,
            ..
        }) = self.completion.as_mut()
            && (next_candidate || previous_candidate)
        {
            if !candidates.is_empty() {
                if previous_candidate {
                    *selected = if *selected == 0 {
                        candidates.len() - 1
                    } else {
                        *selected - 1
                    };
                } else {
                    *selected = (*selected + 1) % candidates.len();
                }
                cx.notify();
            }
            return true;
        }

        let Some(state) = self.completion.take() else {
            return is_plain_tab(keystroke) && self.start_path_completion(keystroke, cx);
        };

        match state {
            CompletionState::Loading { .. } => {
                self.cancel_completion_task();
                cx.notify();
                if is_escape(keystroke) {
                    true
                } else {
                    false
                }
            }
            CompletionState::Open { .. } => {
                if is_escape(keystroke) {
                    self.cancel_completion_task();
                    cx.notify();
                    true
                } else if is_accept_completion(keystroke) {
                    self.accept_completion(state, cx);
                    true
                } else {
                    self.cancel_completion_task();
                    cx.notify();
                    false
                }
            }
        }
    }

    fn start_path_completion(&mut self, trigger: &Keystroke, cx: &mut Context<Self>) -> bool {
        if !TerminalSettings::get_global(cx).path_completion {
            return false;
        }

        let Some(project) = self.project.upgrade() else {
            return false;
        };
        let terminal = self.terminal.read(cx);
        if terminal.vi_mode_enabled()
            || terminal.last_content.mode.contains(Modes::ALT_SCREEN)
            || terminal.is_remote_session()
        {
            return false;
        }

        let Some(cwd) = terminal.working_directory() else {
            return false;
        };
        let command_input = completion_command_input(terminal);
        let Some(command_input) = command_input else {
            return false;
        };
        let Some(token) = parse_last_word(&command_input) else {
            return false;
        };
        if !token.is_eligible() {
            return false;
        }

        let fs = project.read(cx).fs().clone();

        self.completion_generation = self.completion_generation.wrapping_add(1);
        let generation = self.completion_generation;
        self.completion = Some(CompletionState::Loading {
            generation,
            token: token.clone(),
            command_input,
            trigger: trigger.clone(),
        });

        self.completion_task = cx.spawn(async move |this, cx| {
            let task = cx.background_spawn(async move {
                find_candidates(fs.as_ref(), &cwd, &token).await
            });
            let result = task.await;
            this.update(cx, |this, cx| {
                this.finish_path_completion(generation, result, cx)
            })
            .ok();
        });
        cx.notify();
        true
    }

    fn finish_path_completion(
        &mut self,
        generation: u64,
        result: anyhow::Result<Vec<CompletionCandidate>>,
        cx: &mut Context<Self>,
    ) {
        let is_current = matches!(
            &self.completion,
            Some(CompletionState::Loading {
                generation: current,
                ..
            }) if *current == generation
        );
        if !is_current {
            return;
        }

        let Some(CompletionState::Loading {
            token,
            command_input,
            trigger,
            ..
        }) = self.completion.take()
        else {
            return;
        };

        let command_unchanged = completion_command_input(self.terminal.read(cx))
            .is_some_and(|current| current == command_input);
        if !command_unchanged {
            cx.notify();
            return;
        }

        let Ok(candidates) = result else {
            self.process_keystroke(&trigger, cx);
            cx.notify();
            return;
        };
        if candidates.is_empty() {
            self.process_keystroke(&trigger, cx);
            cx.notify();
            return;
        }

        if candidates.len() == 1 {
            let shell_kind = self.terminal.read(cx).shell().shell_kind(cfg!(windows));
            let text = token.candidate_text(&candidates[0], &token.file_prefix, shell_kind);
            self.send_completion_text(&text, cx);
            self.cancel_completion_task();
            cx.notify();
            return;
        }

        // Tab only opens the picker. In particular, do not insert the common
        // prefix here: users should be able to inspect the candidates before
        // anything is written to the shell.
        let current_prefix = token.file_prefix.clone();
        let total_matches = candidates.len();
        let candidates = candidates
            .into_iter()
            .take(MAX_COMPLETION_CANDIDATES)
            .collect();
        self.completion = Some(CompletionState::Open {
            token,
            current_prefix,
            candidates,
            total_matches,
            selected: 0,
        });
        cx.notify();
    }

    fn accept_completion(&mut self, state: CompletionState, cx: &mut Context<Self>) {
        let CompletionState::Open {
            token,
            current_prefix,
            candidates,
            selected,
            ..
        } = state
        else {
            return;
        };
        let Some(candidate) = candidates.get(selected) else {
            cx.notify();
            return;
        };
        if !completion_token_is_current(self.terminal.read(cx), &token, &current_prefix) {
            // The shell line changed while the menu was open (for example an
            // IME commit or a paste). Appending a candidate to the new input
            // would corrupt it, so close the stale menu instead.
            self.completion = None;
            self.cancel_completion_task();
            cx.notify();
            return;
        }
        let shell_kind = self
            .terminal
            .read(cx)
            .shell()
            .shell_kind(cfg!(windows));
        let text = token.candidate_text(candidate, &current_prefix, shell_kind);
        self.send_completion_text(&text, cx);
        self.completion = None;
        self.cancel_completion_task();
        cx.notify();
    }

    fn accept_completion_at(&mut self, selected: usize, cx: &mut Context<Self>) {
        let Some(state) = self.completion.take() else {
            return;
        };
        let CompletionState::Open {
            token,
            current_prefix,
            candidates,
            total_matches,
            ..
        } = state
        else {
            return;
        };
        self.accept_completion(
            CompletionState::Open {
                token,
                current_prefix,
                candidates,
                total_matches,
                selected,
            },
            cx,
        );
    }

    fn send_completion_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        self.terminal
            .update(cx, |terminal, _| terminal.input(text.as_bytes().to_vec()));
    }

    fn cancel_completion_task(&mut self) {
        self.completion_generation = self.completion_generation.wrapping_add(1);
        self.completion_task = Task::ready(());
    }

    fn render_completion_overlay(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (token, candidates, total_matches, selected) = match self.completion.as_ref()? {
            CompletionState::Open {
                token,
                candidates,
                total_matches,
                selected,
                ..
            } => (token.clone(), candidates.clone(), *total_matches, *selected),
            CompletionState::Loading { .. } => return None,
        };

        let (display_offset, shell_kind, bounds, cursor_line, cursor_column) = {
            let terminal = self.terminal.read(cx);
            let content = terminal.last_content();
            (
                content.display_offset,
                terminal.shell().shell_kind(cfg!(windows)),
                content.terminal_bounds,
                content.cursor.point.line.max(0),
                content.cursor.point.column,
            )
        };
        if display_offset != 0 {
            return None;
        }

        let layout = completion_menu_layout(bounds, cursor_line, cursor_column, candidates.len());
        let visible_candidates = layout.visible_candidates;
        let menu_width = cmp::min(px(460.), bounds.width());
        let theme = self.theme(cx);
        let colors = theme.colors();
        let directory_label = if token.directory_prefix.is_empty() {
            ".".to_string()
        } else {
            token.directory_prefix.clone()
        };
        let first_visible = if candidates.len() <= visible_candidates {
            0
        } else {
            selected
                .saturating_sub(visible_candidates / 2)
                .min(candidates.len() - visible_candidates)
        };

        let remaining = total_matches.saturating_sub(candidates.len());
        let rows = candidates
            .iter()
            .enumerate()
            .skip(first_visible)
            .take(visible_candidates)
            .map(|(ix, candidate)| {
                let icon = if candidate.is_dir {
                    IconName::Folder
                } else {
                    IconName::File
                };
                h_flex()
                    .id(("terminal-path-completion", ix))
                    .w_full()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.accept_completion_at(ix, cx);
                    }))
                    .when(ix == selected, |row| {
                        row.bg(colors.ghost_element_selected)
                    })
                    .child(Icon::new(icon).size(IconSize::Small))
                    .child(Label::new(candidate.display_name(shell_kind)).truncate())
            });

        let menu = v_flex()
            .id("terminal-path-completion-menu")
            .absolute()
            .left(layout.left)
            .w(menu_width)
            .max_h(layout.max_height)
            .overflow_hidden()
            .occlude()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background);
        let menu = if let Some(top) = layout.top {
            menu.top(top)
        } else if let Some(bottom) = layout.bottom {
            menu.bottom(bottom)
        } else {
            menu
        };

        Some(
            menu.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .child(
                        Label::new(directory_label)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .child(
                        Label::new(format!(
                            "{} / {}",
                            selected.saturating_add(1),
                            total_matches
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .child(v_flex().w_full().p_1().children(rows))
            .when(remaining > 0, |menu| {
                menu.child(
                    h_flex().px_2().pb_1().child(
                        Label::new(format!("+{remaining}"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_2()
                    .border_t_1()
                    .border_color(colors.border)
                    .px_2()
                    .py_1()
                    .child(
                        Label::new("Up/Down / Tab")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new("Enter / Right")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .into_any_element(),
        )
    }

    /// Attempts to process a keystroke in the terminal. Returns true if handled.
    ///
    /// In vi mode, explicitly triggers a re-render because vi navigation (like j/k)
    /// updates the cursor locally without sending data to the shell, so there's no
    /// shell output to automatically trigger a re-render.
    fn process_keystroke(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        self.process_key_event(keystroke, KeyEventType::Press, cx)
    }

    fn process_key_event(
        &mut self,
        keystroke: &Keystroke,
        event_type: KeyEventType,
        cx: &mut Context<Self>,
    ) -> bool {
        let (handled, vi_mode_enabled) = self.terminal.update(cx, |term, cx| {
            (
                term.try_key_event(
                    keystroke,
                    event_type,
                    TerminalSettings::get_global(cx).option_as_meta,
                ),
                term.vi_mode_enabled(),
            )
        });

        if handled && vi_mode_enabled && event_type != KeyEventType::Release {
            cx.notify();
        }

        // Broadcast relay: surface accepted keystrokes to the panel, which
        // forwards them to the terminal's broadcast-group peers. Emitted only
        // for real key input — paste goes through `paste`/`paste_text` and
        // intentionally never broadcasts, to keep large clipboard payloads
        // from storming every terminal in the group.
        if handled {
            cx.emit(Event::UserInput(keystroke.clone(), event_type));
        }

        handled
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_bell(cx);
        self.pause_cursor_blinking(window, cx);

        let event_type = if event.is_held {
            KeyEventType::Repeat
        } else {
            KeyEventType::Press
        };
        if self.handle_completion_key_down(&event.keystroke, cx) {
            self.completion_consumed_key = Some(event.keystroke.clone());
            cx.stop_propagation();
            return;
        }
        if self.process_key_event(&event.keystroke, event_type, cx) {
            cx.stop_propagation();
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.completion_consumed_key.as_ref() == Some(&event.keystroke) {
            self.completion_consumed_key = None;
            cx.stop_propagation();
            return;
        }
        if self.process_key_event(&event.keystroke, KeyEventType::Release, cx) {
            cx.stop_propagation();
        }
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _| {
            terminal.set_cursor_shape(self.cursor_shape);
            terminal.focus_in();
        });

        let should_blink = match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };

        if should_blink {
            self.blink_manager.update(cx, BlinkManager::enable);
        }

        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn focus_out(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::disable);
        if self.completion.take().is_some() {
            self.cancel_completion_task();
        }
        self.completion_consumed_key = None;
        self.terminal.update(cx, |terminal, _| {
            terminal.focus_out();
            terminal.set_cursor_shape(CursorShape::Hollow);
        });
        // A stale marked range keeps the platform window on the composing path,
        // so the next keystrokes are handed to an IME session that has already
        // ended and never reach the terminal.
        self.clear_marked_text(cx);
        cx.notify();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // TODO: this should be moved out of render
        self.scroll_handle.update(self.terminal.read(cx));

        if let Some(new_display_offset) = self.scroll_handle.future_display_offset.take() {
            self.terminal.update(cx, |term, _| {
                let delta = new_display_offset as i32 - term.last_content.display_offset as i32;
                match delta.cmp(&0) {
                    cmp::Ordering::Greater => term.scroll_up_by(delta as usize),
                    cmp::Ordering::Less => term.scroll_down_by(-delta as usize),
                    cmp::Ordering::Equal => {}
                }
            });
        }

        let terminal_handle = self.terminal.clone();
        let terminal_view_handle = cx.entity();

        let focused = self.focus_handle.is_focused(window);

        let terminal_settings = TerminalSettings::get_global(cx);
        let background_opacity = terminal_settings.background_opacity;
        let wants_blur = terminal_settings.background_blur && background_opacity < 1.0;
        if wants_blur != self.blur_applied {
            self.blur_applied = wants_blur;
            window.set_background_appearance(if wants_blur {
                gpui::WindowBackgroundAppearance::Blurred
            } else {
                gpui::WindowBackgroundAppearance::Opaque
            });
        }

        let theme = self.theme(cx);
        // Keep the coding agent's theme file in sync with the palette this
        // terminal actually paints. `tom` reads it on launch, so a theme change
        // or a per-terminal color scheme is picked up the next time the agent
        // starts, with no extra plumbing.
        publish_agent_theme(&theme);
        // The terminal element paints its own background over its full bounds,
        // so the wrapper only needs a color when the terminal is opaque.
        // Stacking two translucent layers would make the grid darker than the
        // rest of the terminal.
        let container_background = if background_opacity >= 1.0 {
            Some(theme.colors().editor_background)
        } else {
            None
        };

        let (a11y_text, a11y_caret) = accessible_screen_text(&self.terminal.read(cx).last_content);
        let a11y_label: gpui::SharedString = match self
            .custom_title
            .as_ref()
            .filter(|title| !title.trim().is_empty())
        {
            Some(title) => title.clone().into(),
            None => self.terminal.read(cx).title(true).into(),
        };

        div()
            .id("terminal-view")
            .role(Role::TextInput)
            .aria_label(a11y_label)
            .a11y_synthetic_children(move |builder| {
                push_accessible_text_runs(builder, &a11y_text, a11y_caret);
            })
            .size_full()
            .relative()
            .track_focus(&self.focus_handle(cx))
            .key_context(self.dispatch_context(cx))
            .on_action(cx.listener(TerminalView::send_text))
            .on_action(cx.listener(TerminalView::send_keystroke))
            .on_action(cx.listener(TerminalView::copy))
            .on_action(cx.listener(TerminalView::editor_copy))
            .on_action(cx.listener(TerminalView::paste))
            .on_action(cx.listener(TerminalView::editor_paste))
            .on_action(cx.listener(TerminalView::paste_text))
            .on_action(cx.listener(TerminalView::clear))
            .on_action(cx.listener(TerminalView::scroll_line_up))
            .on_action(cx.listener(TerminalView::scroll_line_down))
            .on_action(cx.listener(TerminalView::scroll_page_up))
            .on_action(cx.listener(TerminalView::scroll_page_down))
            .on_action(cx.listener(TerminalView::scroll_to_top))
            .on_action(cx.listener(TerminalView::scroll_to_bottom))
            .on_action(cx.listener(TerminalView::increase_font_size))
            .on_action(cx.listener(TerminalView::decrease_font_size))
            .on_action(cx.listener(TerminalView::reset_font_size))
            .on_action(cx.listener(TerminalView::jump_to_previous_prompt))
            .on_action(cx.listener(TerminalView::jump_to_next_prompt))
            .on_action(cx.listener(TerminalView::copy_last_command_output))
            .on_action(cx.listener(TerminalView::select_last_command_output))
            .on_action(cx.listener(TerminalView::rerun_last_command))
            .on_action(cx.listener(TerminalView::toggle_vi_mode))
            .on_action(cx.listener(TerminalView::open_urls))
            .on_action(cx.listener(TerminalView::show_hints))
            .on_action(cx.listener(TerminalView::show_character_palette))
            .on_action(cx.listener(TerminalView::select_all))
            .on_action(cx.listener(TerminalView::rerun_task))
            .on_action(cx.listener(TerminalView::rename_terminal))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if !this.terminal.read(cx).mouse_mode(event.modifiers.shift) {
                        let had_selection = this.terminal.read(cx).last_content.selection.is_some();
                        if !had_selection {
                            this.terminal.update(cx, |terminal, _| {
                                terminal.select_word_at_event_position(event);
                            });
                        }
                        let has_selection = !had_selection
                            || this
                                .terminal
                                .read(cx)
                                .last_content
                                .selection_text
                                .as_ref()
                                .is_some_and(|text| !text.is_empty());
                        this.deploy_context_menu(event.position, has_selection, window, cx);
                        cx.notify();
                    }
                }),
            )
            .child(
                // TODO: Oddly this wrapper div is needed for TerminalElement to not steal events from the context menu
                div()
                    .id("terminal-view-container")
                    .size_full()
                    .when_some(container_background, |div, background| div.bg(background))
                    .child(TerminalElement::new(
                        terminal_handle,
                        terminal_view_handle,
                        self.workspace.clone(),
                        self.focus_handle.clone(),
                        focused,
                        self.should_show_cursor(focused, cx),
                        self.block_below_cursor.clone(),
                        self.mode.clone(),
                    ))
                    .when(self.content_mode(window, cx).is_scrollable(), |div| {
                        let colors = theme.colors();
                        div.custom_scrollbars(
                            Scrollbars::for_settings::<TerminalScrollbarSettingsWrapper>()
                                .show_along(ScrollAxes::Vertical)
                                .with_stable_track_along(
                                    ScrollAxes::Vertical,
                                    colors.editor_background,
                                )
                                .tracked_scroll_handle(&self.scroll_handle),
                            window,
                            cx,
                        )
                    }),
            )
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
            .children(self.render_completion_overlay(cx))
    }
}

impl Item for TerminalView {
    type Event = ItemEvent;

    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            let terminal = self.terminal().read(cx);
            let title = terminal.title(false);
            let pid = terminal.pid_getter()?.fallback_pid();

            move |_, _| {
                v_flex()
                    .gap_1()
                    .child(Label::new(title.clone()))
                    .child(h_flex().flex_grow_1().child(Divider::horizontal()))
                    .child(
                        Label::new(format!("Process ID (PID): {}", pid))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .into_any_element()
            }
        }))))
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let terminal = self.terminal().read(cx);
        let title = self
            .custom_title
            .as_ref()
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| terminal.title(true));

        let (icon, icon_color, rerun_button) = match terminal.task() {
            Some(terminal_task) => match &terminal_task.status {
                TaskStatus::Running => (
                    IconName::PlayFilled,
                    Color::Disabled,
                    TerminalView::rerun_button(terminal_task),
                ),
                TaskStatus::Unknown => (
                    IconName::Warning,
                    Color::Warning,
                    TerminalView::rerun_button(terminal_task),
                ),
                TaskStatus::Completed { success } => {
                    let rerun_button = TerminalView::rerun_button(terminal_task);

                    if *success {
                        (IconName::Check, Color::Success, rerun_button)
                    } else {
                        (IconName::XCircle, Color::Error, rerun_button)
                    }
                }
            },
            None => (IconName::Terminal, Color::Muted, None),
        };

        let self_handle = self.self_handle.clone();
        h_flex()
            .gap_1()
            .group("term-tab-icon")
            .when(!params.selected, |this| {
                this.track_focus(&self.focus_handle)
            })
            .on_action(move |action: &RenameTerminal, window, cx| {
                self_handle
                    .update(cx, |this, cx| this.rename_terminal(action, window, cx))
                    .ok();
            })
            .child(
                h_flex()
                    .group("term-tab-icon")
                    .child(
                        div()
                            .when(rerun_button.is_some(), |this| {
                                this.hover(|style| style.invisible().w_0())
                            })
                            .child(Icon::new(icon).color(icon_color)),
                    )
                    .when_some(rerun_button, |this, rerun_button| {
                        this.child(
                            div()
                                .absolute()
                                .visible_on_hover("term-tab-icon")
                                .child(rerun_button),
                        )
                    }),
            )
            .child(
                div()
                    .relative()
                    .child(
                        Label::new(title)
                            .color(params.text_color())
                            .when(self.is_renaming(), |this| this.alpha(0.)),
                    )
                    .when_some(self.rename_editor.clone(), |this, editor| {
                        let self_handle = self.self_handle.clone();
                        let self_handle_cancel = self.self_handle.clone();
                        this.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .child(editor)
                                .on_action(move |_: &menu::Confirm, window, cx| {
                                    self_handle
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(true, window, cx)
                                        })
                                        .ok();
                                })
                                .on_action(move |_: &menu::Cancel, window, cx| {
                                    self_handle_cancel
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(false, window, cx)
                                        })
                                        .ok();
                                }),
                        )
                    }),
            )
            .into_any()
    }

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        let title = if let Some(custom_title) =
            self.custom_title.as_ref().filter(|l| !l.trim().is_empty())
        {
            custom_title.clone()
        } else {
            let terminal = self.terminal().read(cx);
            terminal.title(detail == 0)
        };

        match self.notification_progress {
            Some(progress) => format!("{title} · {progress}%").into(),
            None => title.into(),
        }
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn handle_drop(
        &self,
        active_pane: &Pane,
        dropped: &dyn Any,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(project) = self.project.upgrade() else {
            return false;
        };

        if let Some(paths) = dropped.downcast_ref::<ExternalPaths>() {
            let is_local = project.read(cx).is_local();
            if is_local {
                self.add_paths_to_terminal(paths.paths(), window, cx);
                return true;
            }

            return false;
        } else if let Some(tab) = dropped.downcast_ref::<DraggedTab>() {
            let Some(self_handle) = self.self_handle.upgrade() else {
                return false;
            };

            let Some(workspace) = self.workspace.upgrade() else {
                return false;
            };

            let Some(this_pane) = workspace.read(cx).pane_for(&self_handle) else {
                return false;
            };

            let item = if tab.pane == this_pane {
                active_pane.item_for_index(tab.ix)
            } else {
                tab.pane.read(cx).item_for_index(tab.ix)
            };

            let Some(item) = item else {
                return false;
            };

            if item.downcast::<TerminalView>().is_some() {
                let Some(split_direction) = active_pane.drag_split_direction() else {
                    return false;
                };

                let Some(terminal_panel) = workspace.read(cx).panel::<TerminalPanel>(cx) else {
                    return false;
                };

                if !terminal_panel.read(cx).center.panes().contains(&&this_pane) {
                    return false;
                }

                let source = tab.pane.clone();
                let item_id_to_move = item.item_id();
                let is_zoomed = {
                    let terminal_panel = terminal_panel.read(cx);
                    if terminal_panel.active_pane == this_pane {
                        active_pane.is_zoomed()
                    } else {
                        terminal_panel.active_pane.read(cx).is_zoomed()
                    }
                };

                let workspace = workspace.downgrade();
                let terminal_panel = terminal_panel.downgrade();
                // Defer the split operation to avoid re-entrancy panic.
                // The pane may be the one currently being updated, so we cannot
                // call mark_positions (via split) synchronously.
                window
                    .spawn(cx, async move |cx| {
                        cx.update(|window, cx| {
                            let Ok(new_pane) = terminal_panel.update(cx, |terminal_panel, cx| {
                                let new_pane = terminal_panel::new_terminal_pane(
                                    workspace, project, is_zoomed, window, cx,
                                );
                                terminal_panel.apply_tab_bar_buttons(&new_pane, cx);
                                terminal_panel.center.split(
                                    &this_pane,
                                    &new_pane,
                                    split_direction,
                                    cx,
                                );
                                anyhow::Ok(new_pane)
                            }) else {
                                return;
                            };

                            let Some(new_pane) = new_pane.log_err() else {
                                return;
                            };

                            workspace::move_item(
                                &source,
                                &new_pane,
                                item_id_to_move,
                                new_pane.read(cx).active_item_index(),
                                true,
                                window,
                                cx,
                            );
                        })
                        .ok();
                    })
                    .detach();

                return true;
            } else {
                if let Some(project_path) = item.project_path(cx)
                    && let Some(path) = project.read(cx).absolute_path(&project_path, cx)
                {
                    self.add_paths_to_terminal(&[path], window, cx);
                    return true;
                }
            }

            return false;
        } else if let Some(selection) = dropped.downcast_ref::<DraggedSelection>() {
            let project = project.read(cx);
            let paths = selection
                .items()
                .map(|selected_entry| selected_entry.entry_id)
                .filter_map(|entry_id| project.path_for_entry(entry_id, cx))
                .filter_map(|project_path| project.absolute_path(&project_path, cx))
                .collect::<Vec<_>>();

            if !paths.is_empty() {
                self.add_paths_to_terminal(&paths, window, cx);
            }

            return true;
        } else if let Some(&entry_id) = dropped.downcast_ref::<ProjectEntryId>() {
            let project = project.read(cx);
            if let Some(path) = project
                .path_for_entry(entry_id, cx)
                .and_then(|project_path| project.absolute_path(&project_path, cx))
            {
                self.add_paths_to_terminal(&[path], window, cx);
            }

            return true;
        }

        false
    }

    fn tab_extra_context_menu_actions(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn gpui::Action>)> {
        let terminal = self.terminal.read(cx);
        if terminal.task().is_none() {
            vec![("Rename".into(), Box::new(RenameTerminal))]
        } else {
            Vec::new()
        }
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn can_split(&self) -> bool {
        // Terry groups own terminal identity. Clone-on-split would create a new
        // shell that ItemAdded then appends to the group (inflating counts).
        // Prefer MovePane rearrangements of existing group terminals instead.
        false
    }

    fn clone_on_split(
        &self,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let Ok(terminal) = self.project.update(cx, |project, cx| {
            let cwd = project
                .active_project_directory(cx)
                .map(|it| it.to_path_buf());
            project.clone_terminal(self.terminal(), cx, cwd)
        }) else {
            return Task::ready(None);
        };
        cx.spawn_in(window, async move |this, cx| {
            let terminal = terminal.await.log_err()?;
            this.update_in(cx, |this, window, cx| {
                cx.new(|cx| {
                    TerminalView::new(
                        terminal,
                        this.workspace.clone(),
                        workspace_id,
                        this.project.clone(),
                        window,
                        cx,
                    )
                })
            })
            .ok()
        })
    }

    fn is_dirty(&self, cx: &App) -> bool {
        match self.terminal.read(cx).task() {
            Some(task) => task.status == TaskStatus::Running,
            None => self.has_bell(),
        }
    }

    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        let command = {
            let terminal = self.terminal.read(cx);
            if !terminal.is_running_command() {
                return Task::ready(true);
            }
            terminal
                .foreground_process_command_name()
                .or_else(|| terminal.task().map(|task| task.spawned_task.label.clone()))
                .unwrap_or_else(|| terminal.title(false))
        };

        let title = i18n::t("close_running_terminal");
        let detail = format!(
            "{}\n\n{}",
            i18n::t("close_running_terminal_detail"),
            command
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&detail),
            &[i18n::t_str("close"), i18n::t_str("cancel")],
            cx,
        );
        cx.spawn(async move |_this, _cx| answer.await == Ok(0))
    }

    fn directory_for_new_file(&self, cx: &App) -> Option<PathBuf> {
        self.terminal.read(cx).latest_working_directory()
    }

    fn has_conflict(&self, _cx: &App) -> bool {
        false
    }

    fn can_save_as(&self, _cx: &App) -> bool {
        false
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if self.show_breadcrumbs && !self.terminal().read(cx).breadcrumb_text.trim().is_empty() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        Some((
            vec![HighlightedText {
                text: self.terminal().read(cx).breadcrumb_text.clone().into(),
                highlights: vec![],
            }],
            None,
        ))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal().read(cx).task().is_none() {
            if let Some((new_id, old_id)) = workspace.database_id().zip(self.workspace_id) {
                log::debug!(
                    "Updating workspace id for the terminal, old: {old_id:?}, new: {new_id:?}",
                );
                let db = TerminalDb::global(cx);
                let entity_id = cx.entity_id().as_u64();
                cx.background_spawn(async move {
                    db.update_workspace_id(new_id, old_id, entity_id).await
                })
                .detach();
            }
            self.workspace_id = workspace.database_id();
        }
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

impl SerializableItem for TerminalView {
    fn serialized_item_kind() -> &'static str {
        "Terminal"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<workspace::ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let db = TerminalDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "terminals", &db, cx)
    }

    fn serialize(
        &mut self,
        _workspace: &mut Workspace,
        item_id: workspace::ItemId,
        _closing: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let terminal = self.terminal().read(cx);
        if terminal.task().is_some() {
            return None;
        }

        if !self.needs_serialize {
            return None;
        }

        let workspace_id = self.workspace_id?;
        let cwd = terminal.working_directory();
        let custom_title = self.custom_title.clone();

        let shell = terminal.shell();
        let (shell_program, shell_args) = match shell {
            task::Shell::System => (None, None),
            task::Shell::Program(p) => (Some(p.clone()), None),
            task::Shell::WithArguments { program, args, .. } => {
                (Some(program.clone()), Some(args.join(" ")))
            }
        };

        self.needs_serialize = false;

        let db = TerminalDb::global(cx);
        Some(cx.background_spawn(async move {
            if let Some(cwd) = cwd {
                db.save_working_directory(item_id, workspace_id, cwd)
                    .await?;
            }
            db.save_shell(item_id, workspace_id, shell_program, shell_args)
                .await?;
            db.save_custom_title(item_id, workspace_id, custom_title)
                .await?;
            Ok(())
        }))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        self.needs_serialize
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            let (cwd, custom_title, shell) = cx
                .update(|_window, cx| {
                    let db = TerminalDb::global(cx);
                    let from_db = db
                        .get_working_directory(item_id, workspace_id)
                        .log_err()
                        .flatten();
                    let cwd = if from_db
                        .as_ref()
                        .is_some_and(|from_db| !from_db.as_os_str().is_empty())
                    {
                        from_db
                    } else {
                        workspace
                            .upgrade()
                            .and_then(|workspace| default_working_directory(workspace.read(cx), cx))
                    };
                    let custom_title = db
                        .get_custom_title(item_id, workspace_id)
                        .log_err()
                        .flatten()
                        .filter(|title| !title.trim().is_empty());

                    let shell_data = db.get_shell(item_id, workspace_id).log_err();
                    let shell = match shell_data {
                        Some((Some(program), None)) => Some(task::Shell::Program(program)),
                        Some((Some(program), Some(args_str))) => {
                            let args: Vec<String> =
                                args_str.split(' ').map(|s| s.to_string()).collect();
                            Some(task::Shell::WithArguments {
                                program,
                                args,
                                title_override: None,
                            })
                        }
                        _ => None,
                    };

                    (cwd, custom_title, shell)
                })
                .ok()
                .unwrap_or((None, None, None));

            let terminal = project
                .update(cx, |project, cx| project.create_terminal_shell(cwd, cx))
                .await?;
            cx.update(|window, cx| {
                cx.new(|cx| {
                    if let Some(shell) = shell {
                        // HACK: Recreate task if shell was customized.
                        // Ideally we pass shell config to `create_terminal_shell` but that requires refactoring `project::terminals::create_terminal_shell`
                    }
                    let mut view = TerminalView::new(
                        terminal,
                        workspace,
                        Some(workspace_id),
                        project.downgrade(),
                        window,
                        cx,
                    );
                    if custom_title.is_some() {
                        view.custom_title = custom_title;
                    }
                    view
                })
            })
        })
    }
}

impl SearchableItem for TerminalView {
    type Match = Range;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: true,
            word: true,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    /// Clear stored matches
    fn clear_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.terminal().update(cx, |term, _| term.matches.clear())
    }

    /// Store matches returned from find_matches somewhere for rendering
    fn update_matches(
        &mut self,
        matches: &[Self::Match],
        _active_match_index: Option<usize>,
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.matches = matches.to_vec())
    }

    /// Returns the selection content to pre-load into this search
    fn query_suggestion(
        &mut self,
        _seed_query_override: Option<SeedQuerySetting>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        self.terminal()
            .read(cx)
            .last_content
            .selection_text
            .clone()
            .unwrap_or_default()
    }

    /// Focus match at given index into the Vec of matches
    fn activate_match(
        &mut self,
        index: usize,
        _: &[Self::Match],
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.activate_match(index));
        cx.notify();
    }

    /// Add selections for all matches given.
    fn select_matches(
        &mut self,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.select_matches(matches));
        cx.notify();
    }

    /// Get all of the matches for this query, should be done on the background
    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Self::Match>> {
        if let Some(s) = regex_search_for_query(&query) {
            self.terminal()
                .update(cx, |term, cx| term.find_matches(s, cx))
        } else {
            Task::ready(vec![])
        }
    }

    /// Reports back to the search toolbar what the active match should be (the selection)
    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        // Selection head might have a value if there's a selection that isn't
        // associated with a match. Therefore, if there are no matches, we should
        // report None, no matter the state of the terminal

        if !matches.is_empty() {
            if let Some(selection_head) = self.terminal().read(cx).selection_head {
                // If selection head is contained in a match. Return that match
                match direction {
                    Direction::Prev => {
                        // If no selection before selection head, return the first match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .rev()
                                .find(|(_, search_match)| {
                                    search_match.contains(selection_head)
                                        || search_match.start() < selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(0),
                        )
                    }
                    Direction::Next => {
                        // If no selection after selection head, return the last match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .find(|(_, search_match)| {
                                    search_match.contains(selection_head)
                                        || search_match.start() > selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(matches.len().saturating_sub(1)),
                        )
                    }
                }
            } else {
                // Matches found but no active selection, return the first last one (closest to cursor)
                Some(matches.len().saturating_sub(1))
            }
        } else {
            None
        }
    }
    fn replace(
        &mut self,
        _: &Self::Match,
        _: &SearchQuery,
        _token: SearchToken,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
        // Replacement is not supported in terminal view, so this is a no-op.
    }
}

/// Gets the working directory for the given workspace, respecting the user's settings.
/// Falls back to home directory when no project directory is available.
///
/// For remote projects, local-only resolution (home dir fallback, shell expansion,
/// local `is_dir` checks) is skipped -- returning `None` lets the remote shell
/// open in the remote user's home directory by default.
pub fn default_working_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let setting = TerminalSettings::get_global(cx).working_directory.clone();
    default_working_directory_with(workspace, &setting, cx)
}

/// Resolves a working directory with an explicit setting, used by terminal
/// profiles that override the global `working_directory`.
pub fn default_working_directory_with(
    workspace: &Workspace,
    setting: &WorkingDirectory,
    cx: &App,
) -> Option<PathBuf> {
    let is_remote = workspace.project().read(cx).is_remote();
    let directory = match setting {
        WorkingDirectory::CurrentFileDirectory => workspace
            .project()
            .read(cx)
            .active_entry_directory(cx)
            .or_else(|| current_project_directory(workspace, cx)),
        WorkingDirectory::CurrentProjectDirectory => current_project_directory(workspace, cx),
        WorkingDirectory::FirstProjectDirectory => first_project_directory(workspace, cx),
        WorkingDirectory::AlwaysHome => None,
        WorkingDirectory::Always { directory } if !is_remote => shellexpand::full(directory)
            .ok()
            .map(|dir| Path::new(&dir.to_string()).to_path_buf())
            .filter(|dir| dir.is_dir()),
        WorkingDirectory::Always { .. } => None,
    };

    if is_remote {
        directory
    } else {
        directory.or_else(dirs::home_dir)
    }
}

fn current_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    workspace
        .project()
        .read(cx)
        .active_project_directory(cx)
        .as_deref()
        .map(Path::to_path_buf)
        .or_else(|| first_project_directory(workspace, cx))
}

///Gets the first project's home directory, or the home directory
fn first_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let worktree = workspace.worktrees(cx).next()?.read(cx);
    let worktree_path = worktree.abs_path();
    if worktree.root_entry()?.is_dir() {
        Some(worktree_path.to_path_buf())
    } else {
        // If worktree is a file, return its parent directory
        worktree_path.parent().map(|p| p.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::{Entry, Project, ProjectPath, Worktree};
    use remote::RemoteClient;
    use std::path::{Path, PathBuf};
    use util::paths::PathStyle;
    use util::rel_path::RelPath;
    use workspace::item::test::{TestItem, TestProjectItem};
    use workspace::{AppState, MultiWorkspace, SelectedEntry};

    fn expected_drop_text(paths: &[PathBuf]) -> String {
        let mut text = String::new();
        for path in paths {
            text.push(' ');
            text.push_str(&shlex::try_quote(path.to_str().unwrap()).unwrap());
        }
        text.push(' ');
        text
    }

    fn assert_drop_writes_to_terminal(
        pane: &Entity<Pane>,
        terminal_view_index: usize,
        terminal: &Entity<Terminal>,
        dropped: &dyn Any,
        expected_text: &str,
        window: &mut Window,
        cx: &mut Context<MultiWorkspace>,
    ) {
        let _ = terminal.update(cx, |terminal, _| terminal.take_input_log());

        let handled = pane.update(cx, |pane, cx| {
            pane.item_for_index(terminal_view_index)
                .unwrap()
                .handle_drop(pane, dropped, window, cx)
        });
        assert!(handled, "handle_drop should return true for {:?}", dropped);

        let mut input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected exactly one write to terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(written, expected_text);
    }

    #[test]
    fn completion_menu_opens_below_with_a_gap_from_the_command_line() {
        let bounds = TerminalBounds::new(
            px(20.),
            px(10.),
            gpui::Bounds {
                origin: gpui::point(px(10.), px(30.)),
                size: gpui::size(px(500.), px(400.)),
            },
        );

        let layout = completion_menu_layout(bounds, 2, 4, 3);
        assert_eq!(layout.top, Some(px(20. * 3. + COMPLETION_MENU_GAP)));
        assert_eq!(layout.bottom, None);
        assert_eq!(layout.visible_candidates, 3);
    }

    #[test]
    fn completion_menu_flips_above_when_the_prompt_is_near_the_bottom() {
        let bounds = TerminalBounds::new(
            px(20.),
            px(10.),
            gpui::Bounds {
                origin: gpui::point(px(10.), px(30.)),
                size: gpui::size(px(500.), px(400.)),
            },
        );

        let layout = completion_menu_layout(bounds, 19, 4, 3);
        assert_eq!(layout.top, None);
        assert_eq!(
            layout.bottom,
            Some(px(400. - 20. * 19. + COMPLETION_MENU_GAP))
        );
        assert_eq!(layout.visible_candidates, 3);
    }

    // DEC private mode 1049: a program writes this to enter the alternate screen buffer.
    const ENTER_ALT_SCREEN: &[u8] = b"\x1b[?1049h";

    // CSI `1;2A` = cursor-up with the xterm Shift modifier (`1 + 1` for Shift).
    const SHIFT_UP_ESCAPE: &[u8] = b"\x1b[1;2A";

    #[gpui::test]
    async fn escape_cancels_loading_path_completion(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, _terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal_view.update(cx, |view, cx| {
            view.completion = Some(CompletionState::Loading {
                generation: 1,
                token: parse_last_word("ls sr").unwrap(),
                command_input: "ls sr".to_string(),
                trigger: Keystroke::parse("tab").unwrap(),
            });

            assert!(view.handle_completion_key_down(&Keystroke::parse("escape").unwrap(), cx));
            assert!(view.completion.is_none());
        });
    }

    #[gpui::test]
    async fn path_completion_menu_cycles_and_accepts_candidates(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07ls f", cx);
        });

        terminal_view.update(cx, |view, cx| {
            view.completion = Some(CompletionState::Open {
                token: parse_last_word("ls f").unwrap(),
                current_prefix: "f".to_string(),
                candidates: vec![
                    CompletionCandidate {
                        name: "foo".to_string(),
                        is_dir: false,
                    },
                    CompletionCandidate {
                        name: "src".to_string(),
                        is_dir: true,
                    },
                ],
                total_matches: 2,
                selected: 0,
            });

            assert!(view.handle_completion_key_down(&Keystroke::parse("tab").unwrap(), cx));
            assert!(
                matches!(
                    view.completion.as_ref(),
                    Some(CompletionState::Open { selected: 1, .. })
                ),
                "Tab should select the next candidate"
            );

            assert!(view.handle_completion_key_down(&Keystroke::parse("shift-tab").unwrap(), cx));
            assert!(
                matches!(
                    view.completion.as_ref(),
                    Some(CompletionState::Open { selected: 0, .. })
                ),
                "Shift+Tab should select the previous candidate"
            );

            assert!(view.handle_completion_key_down(&Keystroke::parse("down").unwrap(), cx));
            assert!(
                matches!(
                    view.completion.as_ref(),
                    Some(CompletionState::Open { selected: 1, .. })
                ),
                "Down should select the next candidate"
            );

            assert!(view.handle_completion_key_down(&Keystroke::parse("up").unwrap(), cx));
            assert!(
                matches!(
                    view.completion.as_ref(),
                    Some(CompletionState::Open { selected: 0, .. })
                ),
                "Up should select the previous candidate"
            );

            assert!(
                terminal
                    .update(cx, |terminal, _| terminal.take_input_log())
                    .is_empty(),
                "Changing the selected candidate must not write to the shell"
            );

            assert!(view.handle_completion_key_down(&Keystroke::parse("enter").unwrap(), cx));
            assert!(view.completion.is_none());
        });

        assert_eq!(
            terminal.update(cx, |terminal, _| terminal.take_input_log()),
            vec![b"oo ".to_vec()]
        );
    }

    #[gpui::test]
    async fn enter_accepts_path_completion_without_reaching_the_shell(
        cx: &mut TestAppContext,
    ) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07ls s", cx);
        });

        terminal_view.update(cx, |view, _| {
            view.completion = Some(CompletionState::Open {
                token: parse_last_word("ls s").unwrap(),
                current_prefix: "s".to_string(),
                candidates: vec![
                    CompletionCandidate {
                        name: "foo".to_string(),
                        is_dir: false,
                    },
                    CompletionCandidate {
                        name: "src".to_string(),
                        is_dir: true,
                    },
                ],
                total_matches: 2,
                selected: 1,
            });
        });

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        assert!(
            terminal_view.update(&mut cx, |view, _| view.completion.is_none()),
            "Enter should close the completion menu"
        );
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![b"rc/".to_vec()],
            "Enter should only write the selected completion to the shell"
        );
    }

    #[gpui::test]
    async fn arrow_keys_and_escape_drive_path_completion_with_default_keymap(
        cx: &mut TestAppContext,
    ) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal_view.update(cx, |view, _| {
            view.completion = Some(CompletionState::Open {
                token: parse_last_word("ls f").unwrap(),
                current_prefix: "f".to_string(),
                candidates: vec![
                    CompletionCandidate {
                        name: "foo".to_string(),
                        is_dir: false,
                    },
                    CompletionCandidate {
                        name: "src".to_string(),
                        is_dir: true,
                    },
                ],
                total_matches: 2,
                selected: 0,
            });
        });

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        cx.simulate_keystrokes("down");
        assert!(
            terminal_view.read_with(&cx, |view, _| {
                matches!(
                    view.completion.as_ref(),
                    Some(CompletionState::Open { selected: 1, .. })
                )
            }),
            "Down should move the selection when the default keymap is active"
        );

        cx.simulate_keystrokes("up");
        assert!(
            terminal_view.read_with(&cx, |view, _| {
                matches!(
                    view.completion.as_ref(),
                    Some(CompletionState::Open { selected: 0, .. })
                )
            }),
            "Up should move the selection when the default keymap is active"
        );

        cx.simulate_keystrokes("escape");
        assert!(
            terminal_view.read_with(&cx, |view, _| view.completion.is_none()),
            "Escape should close the completion menu"
        );
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "Menu navigation and cancellation must not write to the shell"
        );
    }

    #[gpui::test]
    async fn tab_starts_path_completion_with_default_keymap(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        create_file_wt(project.clone(), "/tmp/root.txt", cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file:///tmp\x07", cx);
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07ls ro", cx);
        });
        cx.run_until_parked();

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.simulate_keystrokes("tab");

        let input_log = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert!(
            input_log == vec![b"ot.txt ".to_vec()],
            "Tab should run Terry's path completion instead of reaching the shell \
             (input_log: {input_log:?})"
        );
    }

    #[gpui::test]
    async fn ssh_command_disables_local_path_completion(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        create_file_wt(project.clone(), "/tmp/root.txt", cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b]7;file://localhost/tmp\x07", cx);
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07ssh web\r\n", cx);
            terminal.write_output(b"\x1b]133;C\x07", cx);
            // The remote hostname matches this machine, so OSC 7 cannot prove
            // that the path belongs to the remote filesystem.
            terminal.write_output(b"\x1b]7;file://localhost/home/web\x07", cx);
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07cat ro", cx);
        });
        cx.run_until_parked();

        terminal_view.update(cx, |view, cx| {
            assert!(
                !view.start_path_completion(&Keystroke::parse("tab").unwrap(), cx),
                "Tab must be forwarded to the remote shell instead of reading /tmp locally"
            );
            assert!(view.completion.is_none());
        });
        assert!(
            terminal
                .update(cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "the local completion path must not write anything to the shell"
        );
    }

    #[gpui::test]
    async fn path_completion_tab_opens_picker_without_inserting_text(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"user@host:~$ ls f", cx);
        });

        terminal_view.update(cx, |view, cx| {
            view.completion = Some(CompletionState::Loading {
                generation: 1,
                token: parse_last_word("ls f").unwrap(),
                command_input: "user@host:~$ ls f".to_string(),
                trigger: Keystroke::parse("tab").unwrap(),
            });
            view.finish_path_completion(
                1,
                Ok(vec![
                    CompletionCandidate {
                        name: "foo".to_string(),
                        is_dir: false,
                    },
                    CompletionCandidate {
                        name: "src".to_string(),
                        is_dir: true,
                    },
                ]),
                cx,
            );

            assert!(
                matches!(
                    view.completion.as_ref(),
                    Some(CompletionState::Open {
                        current_prefix,
                        selected: 0,
                        ..
                    }) if current_prefix == "f"
                ),
                "Tab should open the picker without committing the common prefix"
            );
        });

        assert!(
            terminal
                .update(cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "opening the picker must not write anything to the shell"
        );
    }

    #[gpui::test]
    async fn single_path_completion_is_inserted_without_opening_the_menu(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07ls f", cx);
        });

        terminal_view.update(cx, |view, cx| {
            view.completion = Some(CompletionState::Loading {
                generation: 1,
                token: parse_last_word("ls f").unwrap(),
                command_input: "ls f".to_string(),
                trigger: Keystroke::parse("tab").unwrap(),
            });
            view.finish_path_completion(
                1,
                Ok(vec![CompletionCandidate {
                    name: "foo".to_string(),
                    is_dir: false,
                }]),
                cx,
            );
            assert!(
                view.completion.is_none(),
                "A single match should complete immediately without opening the menu"
            );
        });

        assert_eq!(
            terminal.update(cx, |terminal, _| terminal.take_input_log()),
            vec![b"oo ".to_vec()]
        );
    }

    #[gpui::test]
    async fn accepting_path_completion_closes_picker(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07cd f", cx);
        });

        terminal_view.update(cx, |view, cx| {
            view.completion = Some(CompletionState::Open {
                token: parse_last_word("cd f").unwrap(),
                current_prefix: "f".to_string(),
                candidates: vec![CompletionCandidate {
                    name: "foo".to_string(),
                    is_dir: true,
                }],
                total_matches: 1,
                selected: 0,
            });

            view.accept_completion_at(0, cx);
            assert!(view.completion.is_none());
        });

        assert_eq!(
            terminal.update(cx, |terminal, _| terminal.take_input_log()),
            vec![b"oo/".to_vec()]
        );
    }

    #[gpui::test]
    async fn accepting_path_completion_after_the_line_changes_does_not_insert_text(
        cx: &mut TestAppContext,
    ) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"$ \x1b]133;A\x07\x1b]133;B\x07cat f", cx);
        });

        terminal_view.update(cx, |view, cx| {
            view.completion = Some(CompletionState::Open {
                token: parse_last_word("cat f").unwrap(),
                current_prefix: "f".to_string(),
                candidates: vec![CompletionCandidate {
                    name: "foo".to_string(),
                    is_dir: false,
                }],
                total_matches: 1,
                selected: 0,
            });

            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"\r\x1b[2Kcat fI", cx);
            });
            view.accept_completion_at(0, cx);
            assert!(view.completion.is_none());
        });

        assert!(
            terminal
                .update(cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "a menu for an older command line must not modify the shell input"
        );
    }

    #[gpui::test]
    async fn edit_menu_copy_and_paste_are_available_when_terminal_is_focused(
        cx: &mut TestAppContext,
    ) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.is_action_available(&editor::actions::Copy, cx));
            assert!(window.is_action_available(&editor::actions::Paste, cx));

            cx.write_to_clipboard(gpui::ClipboardItem::new_string("foo".to_string()));
            terminal.update(cx, |terminal, _| terminal.take_input_log());
            window.dispatch_action(Box::new(editor::actions::Paste), cx);
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            let input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
            assert_eq!(input_log, vec![b"foo".to_vec()]);
        });
    }

    #[gpui::test]
    async fn shift_up_scrolls_history_in_normal_screen(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let output = (0..200)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(output.as_bytes(), cx);
                terminal.sync(window, cx);
            });
        });
        terminal.read_with(&cx, |terminal, _| {
            assert!(!terminal.last_content.mode.contains(Modes::ALT_SCREEN));
            assert_eq!(terminal.last_content.display_offset, 0);
        });

        cx.simulate_keystrokes("shift-up");
        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| terminal.sync(window, cx));
        });

        assert_eq!(
            terminal.read_with(&cx, |terminal, _| terminal.last_content.display_offset),
            1,
            "shift-up should scroll terminal history in the normal screen",
        );
        assert!(
            terminal
                .update(&mut cx, |terminal, _| terminal.take_input_log())
                .is_empty(),
            "shift-up in the normal screen should not be forwarded to the shell",
        );
    }

    #[gpui::test]
    async fn shift_up_is_forwarded_to_program_in_alt_screen(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(ENTER_ALT_SCREEN, cx);
                terminal.sync(window, cx);
            });
        });
        terminal.read_with(&cx, |terminal, _| {
            assert!(terminal.last_content.mode.contains(Modes::ALT_SCREEN));
        });

        cx.simulate_keystrokes("shift-up");
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![SHIFT_UP_ESCAPE.to_vec()],
            "shift-up should be forwarded to the program in the alternate screen",
        );
    }

    #[cfg(target_os = "linux")]
    #[gpui::test]
    async fn ctrl_q_is_forwarded_to_terminal_not_quit(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        cx.update(load_default_keymap);
        let (_pane, terminal, _terminal_view) =
            add_display_only_terminal(&project, window_handle, true, cx);

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("ctrl-q");
        assert_eq!(
            terminal.update(&mut cx, |terminal, _| terminal.take_input_log()),
            vec![vec![0x11]],
            "ctrl-q in a focused terminal should send 0x11 to the PTY, not trigger zed::Quit",
        );
    }

    // Working directory calculation tests

    // No Worktrees in project -> home_dir()
    #[gpui::test]
    async fn no_worktree(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_none());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, dirs::home_dir());
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, None);
        });
    }

    #[gpui::test]
    async fn remote_no_worktree_uses_remote_shell_default_cwd(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (_project, workspace) = init_remote_test(cx, server_cx).await;

        cx.read(|cx| {
            let workspace = workspace.read(cx);

            assert!(workspace.project().read(cx).is_remote());
            assert!(workspace.worktrees(cx).next().is_none());
            assert_eq!(default_working_directory(workspace, cx), None);
        });
    }

    // No active entry, but a worktree, worktree is a file -> parent directory
    #[gpui::test]
    async fn no_active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        create_file_wt(project.clone(), "/root.txt", cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
        });
    }

    // No active entry, but a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn no_active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    // Active entry with a work tree, worktree is a file -> worktree_folder()
    #[gpui::test]
    async fn active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_file_wt(project.clone(), "/root2.txt", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // Active entry, with a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_folder_wt(project.clone(), "/root2/", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root2/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // active_entry_directory: No active entry -> returns None (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_no_active_entry(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;

        cx.update(|cx| {
            assert!(project.read(cx).active_entry().is_none());

            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, None);
        });
    }

    // active_entry_directory: Active entry is file -> returns parent directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_file(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        let entry = create_file_in_worktree(wt.clone(), "src/main.rs", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/src").to_path_buf()));
        });
    }

    // active_entry_directory: Active entry is directory -> returns that directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_dir(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    /// Creates a worktree with 1 file: /root.txt
    pub async fn init_test(cx: &mut TestAppContext) -> (Entity<Project>, Entity<Workspace>) {
        let (project, workspace, _) = init_test_with_window(cx).await;
        (project, workspace)
    }

    fn load_default_keymap(cx: &mut App) {
        cx.bind_keys(
            settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .unwrap(),
        );
    }

    fn add_display_only_terminal(
        project: &Entity<Project>,
        window_handle: gpui::WindowHandle<MultiWorkspace>,
        focus: bool,
        cx: &mut TestAppContext,
    ) -> (Entity<Pane>, Entity<Terminal>, Entity<TerminalView>) {
        let project = project.clone();
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let active_pane = workspace.read(cx).active_pane().clone();

                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        CursorShape::default(),
                        terminal::terminal_settings::AlternateScroll::On,
                        None,
                        0,
                        cx.background_executor(),
                        PathStyle::local(),
                    )
                    .subscribe(cx)
                });
                let terminal_view = cx.new(|cx| {
                    TerminalView::new(
                        terminal.clone(),
                        workspace.downgrade(),
                        None,
                        project.downgrade(),
                        window,
                        cx,
                    )
                });

                active_pane.update(cx, |pane, cx| {
                    pane.add_item(
                        Box::new(terminal_view.clone()),
                        true,
                        false,
                        None,
                        window,
                        cx,
                    );
                });

                if focus {
                    let focus_handle = terminal_view.read(cx).focus_handle.clone();
                    focus_handle.focus(window, cx);
                }

                (active_pane, terminal, terminal_view)
            })
            .unwrap()
    }

    /// Creates a worktree with 1 file /root.txt and returns the project, workspace, and window handle.
    async fn init_test_with_window(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        gpui::WindowHandle<MultiWorkspace>,
    ) {
        let params = cx.update(AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let project = Project::test(params.fs.clone(), [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (project, workspace, window_handle)
    }

    async fn init_remote_test(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (Entity<Project>, Entity<Workspace>) {
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let params = cx.update(AppState::test);
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        server_session.add_request_handler::<rpc::proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_entity, _envelope, _cx| async { Ok(rpc::proto::Ack {}) },
        );
        drop(connect_guard);

        let remote_client = RemoteClient::connect_mock(opts, cx).await;
        let project = cx.update(|cx| {
            Project::remote(
                remote_client,
                params.client.clone(),
                params.node_runtime.clone(),
                params.user_store.clone(),
                params.languages.clone(),
                params.fs.clone(),
                false,
                cx,
            )
        });

        let window_handle = cx.add_window({
            let params = params.clone();
            let project_for_workspace = project.clone();
            move |window, cx| {
                window.activate_window();
                let workspace = cx.new(|cx| {
                    Workspace::new(
                        None,
                        project_for_workspace.clone(),
                        params.clone(),
                        window,
                        cx,
                    )
                });
                MultiWorkspace::new(workspace, window, cx)
            }
        });
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (project, workspace)
    }

    /// Creates a file in the given worktree and returns its entry.
    async fn create_file_in_worktree(
        worktree: Entity<Worktree>,
        relative_path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> Entry {
        cx.update(|cx| {
            worktree.update(cx, |worktree, cx| {
                worktree.create_entry(
                    RelPath::new(relative_path.as_ref(), PathStyle::local())
                        .unwrap()
                        .as_ref()
                        .into(),
                    false,
                    None,
                    cx,
                )
            })
        })
        .await
        .unwrap()
        .into_included()
        .unwrap()
    }

    /// Creates a worktree with 1 folder: /root{suffix}/
    async fn create_folder_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, true, path, cx).await
    }

    /// Creates a worktree with 1 file: /root{suffix}.txt
    async fn create_file_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, false, path, cx).await
    }

    async fn create_wt(
        project: Entity<Project>,
        is_dir: bool,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        let (wt, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path, true, cx)
            })
            .await
            .unwrap();

        let entry = cx
            .update(|cx| {
                wt.update(cx, |wt, cx| {
                    wt.create_entry(RelPath::empty_arc(), is_dir, None, cx)
                })
            })
            .await
            .unwrap()
            .into_included()
            .unwrap();

        (wt, entry)
    }

    pub fn insert_active_entry_for(
        wt: Entity<Worktree>,
        entry: Entry,
        project: Entity<Project>,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let p = ProjectPath {
                worktree_id: wt.read(cx).id(),
                path: entry.path,
            };
            project.update(cx, |project, cx| project.set_active_path(Some(p), cx));
        });
    }

    // Terminal drag/drop test

    #[gpui::test]
    async fn test_handle_drop_writes_paths_for_all_drop_types(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;

        let (worktree, _) = create_folder_wt(project.clone(), "/root/", cx).await;
        let first_entry = create_file_in_worktree(worktree.clone(), "first.txt", cx).await;
        let second_entry = create_file_in_worktree(worktree.clone(), "second.txt", cx).await;

        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let first_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: first_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();
        let second_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();

        let (active_pane, terminal, terminal_view) =
            add_display_only_terminal(&project, window_handle, false, cx);

        let tab_item = window_handle
            .update(cx, |_, window, cx| {
                let tab_project_item = cx.new(|_| TestProjectItem {
                    entry_id: Some(second_entry.id),
                    project_path: Some(ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    }),
                    is_dirty: false,
                });
                let tab_item =
                    cx.new(|cx| TestItem::new(cx).with_project_items(&[tab_project_item]));
                active_pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(tab_item.clone()), true, false, None, window, cx);
                });
                tab_item
            })
            .unwrap();

        cx.run_until_parked();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let terminal_view_index =
                    active_pane.read(cx).index_for_item(&terminal_view).unwrap();
                let dragged_tab_index = active_pane.read(cx).index_for_item(&tab_item).unwrap();

                assert!(
                    workspace.read(cx).pane_for(&terminal_view).is_some(),
                    "terminal view not registered with workspace after run_until_parked"
                );

                // Dragging an external file should write its path to the terminal
                let external_paths = ExternalPaths(vec![first_path.clone()].into());
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &external_paths,
                    &expected_drop_text(std::slice::from_ref(&first_path)),
                    window,
                    cx,
                );

                // Dragging a tab should write the path of the tab's item to the terminal
                let dragged_tab = DraggedTab {
                    pane: active_pane.clone(),
                    item: Box::new(tab_item.clone()),
                    ix: dragged_tab_index,
                    detail: 0,
                    is_active: false,
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_tab,
                    &expected_drop_text(std::slice::from_ref(&second_path)),
                    window,
                    cx,
                );

                // Dragging multiple selections should write both paths to the terminal
                let dragged_selection = DraggedSelection {
                    active_selection: SelectedEntry {
                        worktree_id,
                        entry_id: first_entry.id,
                    },
                    marked_selections: Arc::from([
                        SelectedEntry {
                            worktree_id,
                            entry_id: first_entry.id,
                        },
                        SelectedEntry {
                            worktree_id,
                            entry_id: second_entry.id,
                        },
                    ]),
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_selection,
                    &expected_drop_text(&[first_path.clone(), second_path.clone()]),
                    window,
                    cx,
                );

                // Dropping a project entry should write the entry's path to the terminal
                let dropped_entry_id = first_entry.id;
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dropped_entry_id,
                    &expected_drop_text(&[first_path]),
                    window,
                    cx,
                );
            })
            .unwrap();
    }

    // Terminal rename tests

    #[gpui::test]
    async fn test_custom_title_initially_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, _cx| {
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_set_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("frontend".to_string()), cx);
            assert_eq!(view.custom_title(), Some("frontend"));
        });
    }

    #[gpui::test]
    async fn test_set_custom_title_empty_becomes_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("test".to_string()), cx);
            assert_eq!(view.custom_title(), Some("test"));

            view.set_custom_title(Some("".to_string()), cx);
            assert!(view.custom_title().is_none());

            view.set_custom_title(Some("  ".to_string()), cx);
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_custom_title_marks_needs_serialize(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.needs_serialize = false;
            view.set_custom_title(Some("new_label".to_string()), cx);
            assert!(view.needs_serialize);
        });
    }

    #[gpui::test]
    async fn test_tab_content_uses_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("my-server".to_string()), cx);
            let text = view.tab_content_text(0, cx);
            assert_eq!(text.as_ref(), "my-server");
        });

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(None, cx);
            let text = view.tab_content_text(0, cx);
            assert_ne!(text.as_ref(), "my-server");
        });
    }

    async fn draw_standalone_terminal(
        output: &[u8],
        cx: &mut TestAppContext,
    ) -> (gpui::Bounds<Pixels>, gpui::Size<Pixels>) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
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

        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });

        let draw_size = gpui::size(px(400.), px(201.));
        cx.simulate_resize(draw_size);
        cx.draw(gpui::Point::default(), draw_size, |_, _| {
            terminal_view.clone().into_any_element()
        });
        cx.run_until_parked();
        cx.draw(gpui::Point::default(), draw_size, |_, _| {
            terminal_view.clone().into_any_element()
        });

        let bounds = terminal.read_with(cx, |terminal, _| {
            terminal.last_content().terminal_bounds.bounds
        });
        (bounds, draw_size)
    }

    #[gpui::test]
    async fn test_short_standalone_terminal_stays_bottom_anchored_on_resize(
        cx: &mut TestAppContext,
    ) {
        let (bounds, draw_size) = draw_standalone_terminal(b"$ ", cx).await;
        assert!(bounds.origin.y > px(0.));
        assert_eq!(bounds.bottom(), draw_size.height);
    }

    #[gpui::test]
    async fn test_full_standalone_terminal_stays_bottom_anchored_on_resize(
        cx: &mut TestAppContext,
    ) {
        let (bounds, draw_size) = draw_standalone_terminal(
            b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n",
            cx,
        )
        .await;
        assert!(bounds.origin.y > px(0.));
        assert_eq!(bounds.bottom(), draw_size.height);
    }

    #[gpui::test]
    async fn test_short_alt_screen_stays_bottom_anchored_on_resize(cx: &mut TestAppContext) {
        let (bounds, draw_size) = draw_standalone_terminal(b"\x1b[?1049h$ ", cx).await;
        assert!(bounds.origin.y > px(0.));
        assert_eq!(bounds.bottom(), draw_size.height);
    }

    #[gpui::test]
    async fn test_tab_content_shows_terminal_title_when_custom_title_directly_set_empty(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty(),
                "Tab should show terminal title, not empty string; got: '{}'",
                text
            );
        });

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("   ".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty() && text.as_ref() != "   ",
                "Tab should show terminal title, not whitespace; got: '{}'",
                text
            );
        });
    }
}

/// Writes the coding agent's theme file for `theme`, if it changed.
///
/// Called from the terminal's render path, so the write is skipped when the
/// serialized theme is unchanged — otherwise this would run once per frame.
fn publish_agent_theme(theme: &theme::Theme) {
    use std::sync::{Mutex, OnceLock};

    static LAST_WRITTEN: OnceLock<Mutex<String>> = OnceLock::new();

    let json = terminal::agent_theme::TerminalPalette::from_theme(theme).to_theme_json();
    let last = LAST_WRITTEN.get_or_init(|| Mutex::new(String::new()));
    {
        let Ok(mut last) = last.lock() else {
            return;
        };
        if *last == json {
            return;
        }
        // Record before writing so a persistent failure is retried once per
        // theme change rather than on every frame.
        *last = json.clone();
    }
    if let Err(error) = terminal::agent_theme::write_theme_json(&json) {
        log::warn!("could not write the coding agent theme: {error:#}");
    }
}
