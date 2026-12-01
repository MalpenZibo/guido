//! Single-line text editing: [`text_input`] and [`password_input`].
//!
//! The two are one widget, [`TextInput<C>`], over two answers to where the
//! text lives. [`Plain`] mirrors an `RwSignal<String>`, which is what any field
//! wants. [`Masked`] keeps it in the [`Secret`](crate::Secret) behind a [`Password`] and edits
//! it there, in place: nothing about a password is copied, kept for undo, or
//! allowed out through the clipboard. Everything else — the caret, selection,
//! scrolling, styling, focus — is the same code for both, so a password field
//! cannot fall behind the text field it looks like.
//!
//! Styling (background, borders, etc.) should be handled by wrapping in a Container.

use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Duration, Instant};

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use zeroize::Zeroizing;

use crate::animation::IntoAnimated;
use crate::clock::{EventInstant, FrameInstant};
use crate::default_font_family;
use crate::jobs::{JobRequest, RequiredJob, request_job, request_job_at};
use crate::layout::{Constraints, Size};
use crate::reactive::focus::{has_focus_with_keyboard, offer_autofocus};
use crate::reactive::{
    CursorIcon, IntoSignal, Password, Prop, RwSignal, SelectionKind, clipboard_copy, has_focus,
    paste_into, primary_copy, request_focus,
};
use crate::renderer::{PaintContext, char_index_from_x_styled};
use crate::tree::{LayoutCtx, Tree, WidgetId};
use crate::widget_ref::{WidgetRef, register_widget_ref};

use super::container::{AnimationState, declare, get_animated_value};
use super::control::Control;
use super::font::{FontFamily, FontFeatures, FontStyle, FontWeight, LineHeight};
use super::state_layer::{StateWhen, Stateful, state_is_active};
use super::text_style::{DEFAULT_FONT_SIZE, TextStyle};
use super::widget::{Color, Event, EventResponse, Key, MouseButton, Rect, Widget};

/// The caret, selection band and placeholder colours a field declares for
/// itself.
///
/// These three are not text style. A [`Text`](crate::widgets::Text) draws
/// glyphs and nothing else; only a field draws a caret, a band or a
/// placeholder, so only a field is asked about them. They lived in
/// [`TextStyle`] for a while, each with a doc comment admitting that one
/// widget ever read it, which is the shape of a property in the wrong struct.
///
/// Every field is optional and independent, so declaring only the caret colour
/// leaves the selection at its default.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct InputStyle {
    /// Colour of the caret. Defaults to the resolved text colour — a field
    /// that only sets its text colour should not sprout a blue cursor.
    pub(crate) cursor_color: Prop<Color>,
    /// Colour of the selection band drawn behind the selected glyphs.
    pub(crate) selection_color: Prop<Color>,
    /// Colour of the placeholder. Defaults to the text colour at reduced
    /// alpha — a placeholder is the same text, quieter.
    pub(crate) placeholder_color: Prop<Color>,
}

/// Where a declared caret, band or placeholder colour keeps its motion.
///
/// Beside [`InputStyle`] rather than in it, as a text's motions are beside its
/// style, and boxed and absent unless one of the three was declared with one.
#[derive(Default)]
struct InputAnims {
    cursor_color: Option<AnimationState<Color>>,
    selection_color: Option<AnimationState<Color>>,
    placeholder_color: Option<AnimationState<Color>>,
}

impl InputAnims {
    fn states(&mut self) -> [&mut Option<AnimationState<Color>>; 3] {
        [
            &mut self.cursor_color,
            &mut self.selection_color,
            &mut self.placeholder_color,
        ]
    }

    /// Point each motion at the colour now declared, and say whether any is
    /// still on its way.
    ///
    /// During layout, as the text colour's motion is retargeted: the declared
    /// colour has to be read under tracking for a change to reach the motion,
    /// and only a colour with one pays for that read — the rest are read at
    /// paint.
    fn retarget(&mut self, ctx: &mut LayoutCtx, declared: &InputStyle, now: FrameInstant) -> bool {
        let props = [
            declared.cursor_color,
            declared.selection_color,
            declared.placeholder_color,
        ];
        for (state, prop) in self.states().into_iter().zip(props) {
            if let Some(a) = state.as_mut()
                && let Some(color) = prop.get()
            {
                a.retarget(ctx, color, now);
            }
        }
        self.is_animating()
    }

    /// Move each motion on, and say whether any produced a new colour.
    fn advance(&mut self, now: FrameInstant) -> bool {
        self.states()
            .into_iter()
            .flatten()
            .fold(false, |moved, a| a.advance(now).is_changed() | moved)
    }

    fn is_animating(&mut self) -> bool {
        self.states()
            .into_iter()
            .flatten()
            .any(|a| a.is_animating())
    }
}

/// Cursor blink interval in milliseconds
const CURSOR_BLINK_MS: u64 = 530;

/// How much of the text colour a placeholder keeps when nothing overrides it.
/// A placeholder is the same text, quieter — not a different colour to pick.
const PLACEHOLDER_ALPHA: f32 = 0.45;

/// Maximum number of undo history entries
const MAX_HISTORY_SIZE: usize = 100;

/// Padding from edges before scrolling starts
const SCROLL_PADDING: f32 = 2.0;

/// Time window for coalescing similar edits (in milliseconds)
const HISTORY_COALESCE_MS: u64 = 500;

/// The ambient facts of one edit: the width the caret has to stay inside, and
/// when the event that caused it happened.
///
/// Built once in `event` and carried down, the way `Container` carries a
/// `HitContext`. They travelled as two positional parameters through thirteen
/// private methods, of which two actually read the instant — and the next
/// ambient fact would have been a fourteenth.
#[derive(Clone, Copy)]
struct Edit {
    width: f32,
    at: EventInstant,
}

/// Type alias for text input callbacks
type TextCallback = Box<dyn Fn(&str)>;

/// A snapshot of text input state for undo/redo
#[derive(Clone, Debug)]
struct HistoryEntry {
    /// The text content
    text: String,
    /// Cursor position
    cursor: usize,
    /// Selection anchor
    anchor: usize,
}

/// Type of edit operation for history coalescing
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditType {
    Insert,
    Delete,
}

/// Undo/redo history manager
struct History {
    /// Stack of past states (most recent at end)
    undo_stack: VecDeque<HistoryEntry>,
    /// Stack of undone states for redo
    redo_stack: VecDeque<HistoryEntry>,
    /// Time of last edit (for coalescing)
    last_edit_time: EventInstant,
    /// Type of last edit (for coalescing)
    last_edit_type: Option<EditType>,
}

impl History {
    fn new() -> Self {
        Self {
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            last_edit_time: Instant::now().into(),
            last_edit_type: None,
        }
    }

    /// Push a new state to history (clears redo stack)
    /// Uses coalescing to merge similar edits within a time window
    fn push(&mut self, entry: HistoryEntry, edit_type: EditType, at: EventInstant) {
        let since_last = at.duration_since(self.last_edit_time);

        // Coalesce similar edits within the time window
        let should_coalesce = self.last_edit_type == Some(edit_type)
            && since_last < Duration::from_millis(HISTORY_COALESCE_MS)
            && !self.undo_stack.is_empty();

        if !should_coalesce {
            self.undo_stack.push_back(entry);
            self.redo_stack.clear();

            // Limit history size
            if self.undo_stack.len() > MAX_HISTORY_SIZE {
                self.undo_stack.pop_front();
            }
        }

        self.last_edit_time = at;
        self.last_edit_type = Some(edit_type);
    }

    /// Reset coalescing state (call after non-edit operations like undo/redo)
    fn reset_coalescing(&mut self) {
        self.last_edit_type = None;
    }

    /// Undo: pop from undo stack, push current to redo stack
    fn undo(&mut self, current: HistoryEntry) -> Option<HistoryEntry> {
        if let Some(previous) = self.undo_stack.pop_back() {
            self.redo_stack.push_back(current);
            Some(previous)
        } else {
            None
        }
    }

    /// Redo: pop from redo stack, push current to undo stack
    fn redo(&mut self, current: HistoryEntry) -> Option<HistoryEntry> {
        if let Some(next) = self.redo_stack.pop_back() {
            self.undo_stack.push_back(current);
            Some(next)
        } else {
            None
        }
    }
}

/// What a piece of [`word_segments`] is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Piece {
    /// It holds a letter or a digit.
    Word,
    /// It is all whitespace.
    Space,
    /// Anything else: punctuation, a symbol, an emoji.
    Punctuation,
}

/// `text` cut where Unicode's word segmentation (UAX #29) cuts it, as GTK, Qt
/// and the browsers do: each piece as a range of characters, and what it is.
/// `example.com` and `don't` are one word each; `/usr/local` is two, with a
/// slash before each.
///
/// The one rule for both Ctrl+arrow and a double click, so the two agree about
/// where a word ends.
fn word_segments(text: &str) -> impl Iterator<Item = (Range<usize>, Piece)> + '_ {
    let mut end = 0;
    text.split_word_bounds().map(move |segment| {
        let start = end;
        end += segment.chars().count();
        let piece = if segment.chars().any(char::is_alphanumeric) {
            Piece::Word
        } else if segment.chars().all(char::is_whitespace) {
            Piece::Space
        } else {
            Piece::Punctuation
        };
        (start..end, piece)
    })
}

/// What a selection drag extends by, which is decided by the press that began
/// it: the first of a run drags characters, the second words, the third the
/// whole line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drag {
    Chars,
    /// The word the double click landed on, in characters: the selection
    /// never shrinks past it, and grows from it a word at a time.
    Words {
        start: usize,
        end: usize,
    },
    /// A single line has nothing between a word and all of it.
    All,
}

/// Selection state tracking anchor and cursor positions
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Where selection started (anchor point)
    pub anchor: usize,
    /// Current cursor position
    pub cursor: usize,
}

impl Selection {
    /// Create a new selection with cursor at given position (no selection)
    pub fn new(pos: usize) -> Self {
        Self {
            anchor: pos,
            cursor: pos,
        }
    }

    /// Check if there is an active selection (anchor != cursor)
    pub fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    /// Get the start and end of the selection (min, max)
    pub fn range(&self) -> (usize, usize) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Collapse selection to cursor position
    pub fn collapse(&mut self) {
        self.anchor = self.cursor;
    }
}

/// Where a field's text lives, and what may be done with it.
///
/// Public so that [`TextInput<C>`] can name it, and in a private module so that
/// nothing outside the crate can implement it: the two answers are [`Plain`]
/// and [`Masked`], and a third would be a field the rules above were never
/// asked about.
mod content {
    use std::ops::Range;

    pub trait Content: 'static {
        /// Whether the text is hidden: never copied out, and a Ctrl+arrow
        /// does not reveal where its words end.
        const HIDDEN: bool;

        /// Lend the text, untracked: the editing below runs from events. For
        /// finding positions in it, never for copying it out — that is
        /// [`snapshot`](Self::snapshot)'s to allow.
        fn with_text<R>(&self, f: impl FnOnce(&str) -> R) -> R;

        /// A copy for the undo history, or `None` where there may be no
        /// copy — which is also what turns undo off.
        fn snapshot(&self) -> Option<String>;

        /// Replace a byte range, in place, and tell whoever is listening.
        /// `Some` with the new character count when what they did with it
        /// replaced the text.
        fn replace(&mut self, range: Range<usize>, with: &str) -> Option<usize>;

        /// Read the text back in layout, tracked. `Some` with the new character
        /// count when what is displayed differs from `char_count` characters
        /// of what was displayed before.
        fn refresh(&mut self, char_count: usize) -> Option<usize>;

        /// What is drawn for `char_count` characters.
        fn display(&self, char_count: usize) -> String;

        /// Enter. `Some` with the new character count when what the submit
        /// did replaced the text.
        fn submit(&mut self) -> Option<usize>;
    }
}

use content::Content;

/// A field's text as an ordinary `String`, mirrored from an `RwSignal`.
///
/// What [`text_input`] builds. The signal is the application's, and the
/// field writes every edit back to it.
pub struct Plain {
    value: RwSignal<String>,
    text: String,
    on_change: Option<TextCallback>,
    on_submit: Option<TextCallback>,
}

impl Plain {
    /// Make `value` the text, if it is not already. `Some` with the new
    /// character count when it was not.
    fn adopt(&mut self, value: &str) -> Option<usize> {
        if self.text == value {
            return None;
        }
        self.text.clear();
        self.text.push_str(value);
        Some(self.text.chars().count())
    }

    /// What a callback just wrote to the signal, read now rather than at the
    /// next layout: the loop hands a surface every queued event before laying
    /// it out, and the next key in the batch must edit the text as the
    /// callback left it (#725).
    fn written_back(&mut self) -> Option<usize> {
        let value = self.value;
        value.with_untracked(|value| self.adopt(value))
    }
}

impl Content for Plain {
    const HIDDEN: bool = false;

    fn with_text<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        f(&self.text)
    }

    fn snapshot(&self) -> Option<String> {
        Some(self.text.clone())
    }

    fn replace(&mut self, range: Range<usize>, with: &str) -> Option<usize> {
        self.text.replace_range(range, with);
        self.value.set(self.text.clone());
        let callback = self.on_change.as_ref()?;
        callback(&self.text);
        self.written_back()
    }

    fn refresh(&mut self, _char_count: usize) -> Option<usize> {
        let value = self.value;
        value.with(|value| self.adopt(value))
    }

    fn display(&self, _char_count: usize) -> String {
        self.text.clone()
    }

    fn submit(&mut self) -> Option<usize> {
        let callback = self.on_submit.as_ref()?;
        callback(&self.text);
        self.written_back()
    }
}

/// A field's text as a [`Secret`](crate::Secret), behind a [`Password`].
///
/// What [`password_input`] builds. The field edits the secret where it lies,
/// and draws [`mask_char`](TextInput::mask_char) once per character without
/// ever reading what the characters are — unless it is told to
/// [`reveal`](TextInput::reveal) them.
pub struct Masked {
    password: Password,
    mask_char: Prop<char>,
    cached_mask_char: char,
    reveal: Prop<bool>,
    cached_reveal: bool,
    on_submit: Option<Box<dyn Fn()>>,
}

impl Content for Masked {
    const HIDDEN: bool = true;

    fn with_text<R>(&self, f: impl FnOnce(&str) -> R) -> R {
        self.password.with_untracked(|secret| f(secret.expose()))
    }

    fn snapshot(&self) -> Option<String> {
        // A history of a password is copies of it. GTK turns undo off for
        // invisible text for the same reason.
        None
    }

    fn replace(&mut self, range: Range<usize>, with: &str) -> Option<usize> {
        self.password
            .edit(|secret| secret.replace_range(range, with));
        None
    }

    fn refresh(&mut self, char_count: usize) -> Option<usize> {
        // The count, not the text: counting borrows the secret and keeps
        // nothing, and the count is all the display is made of.
        let now = self.password.with(|secret| secret.expose().chars().count());
        let mask_char = self.mask_char.get_or('•');
        let reveal = self.reveal.get_or(false);
        let changed = now != char_count
            || mask_char != self.cached_mask_char
            || reveal != self.cached_reveal
            // What is drawn while revealed is the text itself, which can change
            // without its length changing.
            || reveal;
        self.cached_mask_char = mask_char;
        self.cached_reveal = reveal;
        changed.then_some(now)
    }

    fn display(&self, char_count: usize) -> String {
        if self.cached_reveal {
            return self.with_text(str::to_owned);
        }
        std::iter::repeat_n(self.cached_mask_char, char_count).collect()
    }

    fn submit(&mut self) -> Option<usize> {
        // Enter only says so. Whether the text leaves the field — `take`, and
        // it is empty — or stays while a duplicate is checked is the
        // application's to decide, and the answer is read back here.
        let callback = self.on_submit.as_ref()?;
        callback();
        Some(self.with_text(|text| text.chars().count()))
    }
}

/// A single-line text field, over where its text lives.
///
/// `TextInput` is the plain one, bound to an `RwSignal<String>` by
/// [`text_input`]; [`PasswordInput`] keeps its text in a [`Password`] and is
/// built by [`password_input`].
pub struct TextInput<C = Plain> {
    content: C,
    cached_char_count: usize,
    /// Wiped whenever it is replaced or dropped: for a revealed password it is
    /// the text itself.
    cached_display_text: Zeroizing<String>,
    display_text_dirty: bool,

    // Measurement cache (avoid repeated text shaping in paint)
    /// Total width of display text
    cached_text_width: f32,
    /// Cumulative width at each character index (length = char_count + 1)
    /// cached_glyph_positions[i] = width of text[0..i]
    cached_glyph_positions: Vec<f32>,
    /// Whether measurements need to be recalculated
    measurements_dirty: bool,

    // Metrics resolved from the enclosing container's style. Cached because a
    // change to any of them invalidates the glyph measurements below.
    cached_font_size: f32,
    cached_font_family: FontFamily,
    cached_font_weight: FontWeight,
    cached_font_style: FontStyle,
    cached_font_features: FontFeatures,
    cached_line_height: LineHeight,
    cached_letter_spacing: f32,
    /// The height of one line of this style, which is the field's height.
    cached_line_box: f32,

    /// Whether the text refuses to change. Not the same as disabled: a
    /// read-only field still takes the focus, still says so, and still lets a
    /// selection be made and copied — it only refuses the edit.
    readonly: Prop<bool>,

    /// Whether a caret is drawn at all. Off costs nothing: no caret, no blink,
    /// nothing to wake the loop for.
    caret: Prop<bool>,
    cached_caret: bool,

    /// See [`cursor`](Self::cursor).
    cursor: Prop<CursorIcon>,

    /// Handle for application code to reach this input — to focus it, mostly.
    widget_ref: Option<WidgetRef>,
    /// Shown while the value is empty. Reactive: a prompt that changes — PAM
    /// asking a different question — changes what the empty field says.
    placeholder: Prop<String>,

    /// An unmade offer of the initial focus. Cleared once made, so autofocus is
    /// a *first layout* behaviour rather than something that fights the user on
    /// every relayout.
    autofocus_pending: bool,

    // Selection state
    selection: Selection,

    // Cursor blinking
    cursor_visible: bool,
    last_cursor_toggle: FrameInstant,

    /// A selection being dragged out, and by what it grows.
    drag: Option<Drag>,

    // Mouse hover state (for cursor icon)
    is_hovered: bool,
    /// The same fact behind a signal, so a state override resolving it
    /// subscribes. Written next to `is_hovered`, never instead of it: the
    /// cursor logic reads a bool on the event path, where a subscription
    /// would be noise.
    hover: RwSignal<bool>,

    // Undo/redo history
    history: History,

    // Horizontal scroll offset for text overflow
    scroll_offset: f32,
    /// A replaced text whose scroll is still to be fitted to the field's
    /// width. Every layout fits it until the field is painted, because a
    /// parent can lay the field out again, narrower, after the layout that
    /// read the text back: a row that overflows does. Cleared when the field
    /// is next painted; a field the frame does not paint keeps fitting.
    scroll_fit_pending: Cell<bool>,

    /// What this input declares about its own text, and about the furniture
    /// only it draws. Boxed and absent by default.
    text_style: Option<Box<TextStyle>>,
    /// How the declared colour and size move, when declared with a motion.
    text_anims: Option<Box<crate::widgets::text_style::TextAnims>>,
    input_style: Option<Box<InputStyle>>,
    /// How the declared caret, band and placeholder colours move, when
    /// declared with a motion.
    input_anims: Option<Box<InputAnims>>,
    /// Overrides that apply while this field's control is in a state, in
    /// declaration order.
    states: Vec<(StateWhen, TextStyle)>,
}

/// A field whose text is a [`Secret`](crate::Secret) behind a [`Password`].
pub type PasswordInput = TextInput<Masked>;

impl TextInput<Plain> {
    /// Create a TextInput with a Signal for two-way binding.
    /// Changes made in the TextInput will be written back to the signal.
    pub fn new(signal: RwSignal<String>) -> Self {
        // Use get_untracked() to avoid registering layout dependencies during widget creation.
        // Layout dependencies should only be registered during the widget's own layout phase.
        let text = signal.get_untracked();
        let char_count = text.chars().count();
        Self::with_content(
            Plain {
                value: signal,
                text,
                on_change: None,
                on_submit: None,
            },
            char_count,
        )
    }

    /// Set callback for text changes
    pub fn on_change<F: Fn(&str) + 'static>(mut self, callback: F) -> Self {
        self.content.on_change = Some(Box::new(callback));
        self
    }

    /// Set callback for submit (Enter key)
    pub fn on_submit<F: Fn(&str) + 'static>(mut self, callback: F) -> Self {
        self.content.on_submit = Some(Box::new(callback));
        self
    }
}

impl TextInput<Masked> {
    /// A field over `password`, which it reads and edits in place.
    pub fn new_password(password: Password) -> Self {
        let char_count = password.with_untracked(|secret| secret.expose().chars().count());
        Self::with_content(
            Masked {
                password,
                mask_char: Prop::Unset,
                cached_mask_char: '•',
                reveal: Prop::Unset,
                cached_reveal: false,
                on_submit: None,
            },
            char_count,
        )
    }

    /// The character drawn for each one typed (default: '•').
    pub fn mask_char<M>(mut self, c: impl IntoSignal<char, M>) -> Self {
        self.content.mask_char = c.into_prop();
        self
    }

    /// Draw the text itself rather than its mask, while this says so — the
    /// eye button beside a password box.
    ///
    /// Declared rather than rebuilt, so the caret, the selection and the focus
    /// stay where they were. What stays hidden is everything else: nothing is
    /// copied or cut out, and there is no undo.
    ///
    /// **Drawing the text puts copies of it where drawing any text does.**
    /// Shaping makes temporary copies of what it shapes and frees them
    /// unwiped, and the measurement and render caches keep what they shaped —
    /// all ordinary memory, none of it guido's to wipe. The secret itself
    /// stays where it was, and the field's own copy of what it drew is wiped
    /// when it is replaced. GTK 4's peek icon makes the same trade: while the
    /// text is shown, it is laid out like any other.
    pub fn reveal<M>(mut self, reveal: impl IntoSignal<bool, M>) -> Self {
        self.content.reveal = reveal.into_prop();
        self
    }

    /// Called on Enter.
    ///
    /// The text is not handed over: the callback reaches it through the
    /// [`Password`], as a button beside the field would, and chooses —
    /// [`take`](Password::take) moves it out and empties the field,
    /// [`duplicate`](crate::Secret::duplicate) keeps the field as it is while a copy
    /// is checked. Either way it stays a [`Secret`](crate::Secret), which is `Send`, so PAM
    /// can have it on another thread.
    pub fn on_submit<F: Fn() + 'static>(mut self, callback: F) -> Self {
        self.content.on_submit = Some(Box::new(callback));
        self
    }
}

impl<C: Content> TextInput<C> {
    fn with_content(content: C, cached_char_count: usize) -> Self {
        let default_family = default_font_family();
        Self {
            content,
            cached_char_count,
            cached_display_text: Zeroizing::new(String::new()),
            display_text_dirty: true,
            cached_text_width: 0.0,
            cached_glyph_positions: Vec::new(),
            measurements_dirty: true,
            cached_font_size: DEFAULT_FONT_SIZE,
            cached_font_family: default_family,
            cached_font_weight: FontWeight::NORMAL,
            cached_font_style: FontStyle::Normal,
            cached_font_features: FontFeatures::new(),
            cached_line_height: LineHeight::Normal,
            cached_letter_spacing: 0.0,
            cached_line_box: 0.0,
            readonly: Prop::Unset,
            caret: Prop::Unset,
            cached_caret: true,
            cursor: Prop::Const(CursorIcon::Text),
            widget_ref: None,
            placeholder: Prop::Unset,
            autofocus_pending: false,
            selection: Selection::new(0),
            cursor_visible: true,
            last_cursor_toggle: Instant::now().into(),
            drag: None,
            is_hovered: false,
            hover: crate::reactive::signal::create_signal(false),
            history: History::new(),
            scroll_offset: 0.0,
            scroll_fit_pending: Cell::new(false),
            text_style: None,
            text_anims: None,
            input_style: None,
            input_anims: None,
            states: Vec::new(),
        }
    }

    /// Give up the hover.
    ///
    /// Two events mean the same thing — the pointer moved out of the bounds, or
    /// it left the surface — and both used to spell it out. The
    /// guard lives here rather than at the call sites so that neither can
    /// forget it: an unchanged pointer move must not cost a signal write.
    fn release_pointer(&mut self) {
        if self.is_hovered {
            self.is_hovered = false;
            self.hover.set(false);
        }
    }

    /// Whether an override applies — see [`state_is_active`]. With no control
    /// above, the field is its own unit, and it already tracks the pointer for
    /// its cursor.
    fn is_state_active(&self, id: WidgetId, control: Option<&Control>, when: &StateWhen) -> bool {
        state_is_active(id, control, when, Some(self.hover))
    }

    fn resolved_input_style(&self) -> InputStyle {
        self.input_style.as_deref().copied().unwrap_or_default()
    }

    /// Refuse edits, and nothing else.
    ///
    /// For the field whose answer is already in flight: a lock screen that has
    /// sent the password to PAM must stop taking the characters typed while it
    /// waits, because they can never be sent and are thrown away when the
    /// answer arrives.
    ///
    /// **It keeps the focus, and the ring that says so.** That is the whole
    /// reason this is not
    /// [`Container::enabled`](crate::widgets::Container::enabled): a disabled
    /// thing is not available and gives the keyboard up, while a read-only one
    /// is still where your typing is aimed — on a multi-monitor lock screen the
    /// `when_focused` ring is the only thing naming the screen. Every toolkit
    /// keeps these two apart for exactly this reason: `readonly` beside
    /// `disabled` on the web, `setReadOnly` beside `setEnabled` in Qt,
    /// `readOnly` beside `enabled` in Flutter.
    ///
    /// The caret is not part of it. A field that should stop blinking while it
    /// waits says so with the property that owns that —
    /// [`caret`](Self::caret) — driven by the same signal.
    ///
    /// ```
    /// use guido::prelude::*;
    ///
    /// let value = create_signal(String::new());
    /// let busy = create_signal(false);
    /// let _ = text_input(value).readonly(busy).caret(move || !busy.get());
    /// ```
    ///
    /// What it refuses is every *edit*: typing, backspace, delete, paste, cut
    /// and undo. What it keeps is everything that only reads — the caret moves,
    /// a selection can be made and copied, and `Enter` still reaches
    /// [`on_submit`](Self::on_submit), which is Qt's line and the one a caller
    /// can put its own guard behind.
    pub fn readonly<M>(mut self, readonly: impl IntoSignal<bool, M>) -> Self {
        self.readonly = readonly.into_prop();
        self
    }

    /// Attach a handle, so application code can move the keyboard here.
    ///
    /// The container has the same builder; put the ref on the *input* when what
    /// you mean is "focus this field", since a container around it given the
    /// focus keeps it, and the field never hears the keys.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// let field = create_widget_ref();
    /// // ...
    /// container().on_click(move || field.focus());
    /// ```
    pub fn widget_ref(mut self, widget_ref: WidgetRef) -> Self {
        self.widget_ref = Some(widget_ref);
        self
    }

    /// Text to show while the field is empty.
    ///
    /// Drawn in the placeholder colour — this field's text colour at reduced
    /// alpha unless it declares
    /// [`placeholder_color`](Self::placeholder_color) — and
    /// never masked, since it is a label rather than a value: a password field
    /// with a placeholder shows the word, not bullets.
    ///
    /// Reactive, so a prompt that changes changes the empty field with it.
    pub fn placeholder<M>(mut self, text: impl IntoSignal<String, M>) -> Self {
        self.placeholder = text.into_prop();
        self
    }

    /// Draw no caret, keeping the focus and everything it carries — click to
    /// position, drag to select, the keyboard.
    ///
    /// For a field where the caret says nothing: a masked one, where every
    /// character looks the same and you are always at the end. swaylock draws no
    /// caret for that reason.
    ///
    /// It is also the cheapest field there is. A blinking caret is the one thing
    /// a still screen redraws on its own, twice a second, forever; without it an
    /// idle surface wakes the loop for nothing at all.
    pub fn no_caret(self) -> Self {
        self.caret(false)
    }

    /// Whether a caret is drawn at all.
    ///
    /// The property [`no_caret`](Self::no_caret) is the shorthand for. Read
    /// where the rest of the declared values are read, so a field can be told
    /// to stop drawing one without being rebuilt and losing its focus.
    pub fn caret<M>(mut self, caret: impl IntoSignal<bool, M>) -> Self {
        self.caret = caret.into_prop();
        self
    }

    /// The shape the pointer takes over the field: the I-beam unless said
    /// otherwise.
    ///
    /// It is claimed on every pointer event inside the field, a press as well
    /// as a move, and the field is inside whatever declared a shape around it,
    /// so this is the one place a field's shape can be changed. A masked field
    /// with no caret has nothing a click could place, and on a surface with no
    /// pointer it should not bring one back:
    ///
    /// ```
    /// # use guido::prelude::*;
    /// # let secret = create_password();
    /// password_input(secret)
    ///     .no_caret()
    ///     .cursor(CursorIcon::Hidden);
    /// ```
    ///
    /// It takes a signal, as [`Container::cursor`](crate::widgets::Container::cursor)
    /// does, and a shape that changes under a still pointer goes out without
    /// waiting for it to move.
    pub fn cursor<M>(mut self, cursor: impl IntoSignal<CursorIcon, M>) -> Self {
        self.cursor = cursor.into_prop();
        self
    }

    /// Take keyboard focus when this input first appears, unless a widget on
    /// its own surface has it.
    ///
    /// For a screen that exists to be typed into — a lock screen, a search
    /// overlay, a dialog with one field — where making the user click first is
    /// the wrong answer, and where there is no cursor to click *with* on a
    /// surface that has no pointer.
    ///
    /// The offer is made once, at the input's first layout. Three things
    /// shape it:
    ///
    /// - *once*, so a relayout does not drag focus back from wherever the user
    ///   has since put it
    /// - *never from its own surface*, so two autofocusing inputs side by side do
    ///   not fight — the first laid out wins
    /// - *with the keyboard*, when the focus is on another surface: the input
    ///   takes it only once the keyboard is on its own surface. A popup opened
    ///   from a focused field gets its focus when the keyboard reaches it,
    ///   and the field below gets it back when the popup closes. A lock screen
    ///   built for a monitor plugged in mid-lock does not pull the focus off
    ///   the one being typed into, and has it if the keyboard comes to it.
    ///
    /// The equivalent elsewhere: Flutter's `autofocus: true`, Floem's
    /// `autofocus` focus-nav flag, `forward-focus` on a Slint window.
    pub fn autofocus(mut self) -> Self {
        self.autofocus_pending = true;
        self
    }

    /// Get the display text (masked for a password), using cache when clean
    fn display_text(&mut self) -> &str {
        if self.display_text_dirty {
            self.cached_display_text = Zeroizing::new(self.content.display(self.cached_char_count));
            self.display_text_dirty = false;
        }
        &self.cached_display_text
    }

    /// Get the display text for immutable contexts (for paint)
    fn display_text_cached(&self) -> &str {
        &self.cached_display_text
    }

    /// Update cached glyph positions if measurements are dirty.
    /// Call this from layout() to ensure measurements are ready for paint().
    fn update_measurements(&mut self) {
        if !self.measurements_dirty {
            return;
        }

        // Ensure display text is current
        let _ = self.display_text();
        let display = &self.cached_display_text;
        let font_size = self.cached_font_size;
        let font_family = &self.cached_font_family;
        let font_weight = self.cached_font_weight;
        let font_style = self.cached_font_style;
        let font_features = self.cached_font_features;
        let letter_spacing = self.cached_letter_spacing;

        // Build cumulative position array (positions[i] = x of the boundary
        // before character i) by shaping the text ONCE. The previous
        // implementation measured every prefix — O(n) shaping passes of
        // O(n) text per keystroke — and flooded the measurement cache with
        // one entry per prefix.
        self.cached_glyph_positions = crate::renderer::measure_char_positions_styled(
            display,
            font_size,
            *font_family,
            font_weight,
            font_style,
            font_features,
            letter_spacing,
        );
        self.cached_text_width = self
            .cached_glyph_positions
            .last()
            .copied()
            .unwrap_or_default();
        self.cached_line_box = crate::renderer::measure_line_height(
            font_size,
            *font_family,
            font_weight,
            font_style,
            font_features,
            self.cached_line_height,
        );

        self.measurements_dirty = false;
    }

    /// Get cached width at a character index (0 to char_count inclusive)
    fn cached_width_at_char(&self, char_index: usize) -> f32 {
        self.cached_glyph_positions
            .get(char_index)
            .copied()
            .unwrap_or(self.cached_text_width)
    }

    /// Convert a character index to a byte index in the text
    fn char_to_byte_index(&self, char_index: usize) -> usize {
        self.content.with_text(|text| {
            text.char_indices()
                .nth(char_index)
                .map(|(i, _)| i)
                .unwrap_or(text.len())
        })
    }

    /// Convert a character range to a byte range in the cached value
    fn char_range_to_byte_range(&self, start: usize, end: usize) -> (usize, usize) {
        let byte_start = self.char_to_byte_index(start);
        let byte_end = self.char_to_byte_index(end);
        (byte_start, byte_end)
    }

    /// Refresh cached values from the bound signal and this field's style.
    ///
    /// The reads belong to this input because the call its layout is made
    /// inside does — see `LayoutCtx::layout_child` — so a change to a declared
    /// metric re-lays-out this input and nothing else.
    fn refresh(&mut self, ctx: &mut LayoutCtx, id: WidgetId) -> f32 {
        let (
            new_font_size,
            new_font_family,
            new_font_weight,
            new_font_style,
            new_font_features,
            new_line_height,
            new_letter_spacing,
            overflow,
            new_color,
        ) = {
            let style = self.resolved_text_style(ctx.tree_ref(), id);

            // Assigned here rather than returned, as the font metrics are:
            // the rule in this function is that a value comes back through
            // the tuple only when it is compared against its cache below to
            // raise a dirty flag.
            self.cached_caret = self.caret.get_or(true);

            (
                style.font_size(id),
                style.font_family(),
                style.font_weight(),
                style.font_style(),
                style.font_features(),
                style.line_height(),
                style.letter_spacing(id),
                crate::widgets::text::decoration_overflow(style.stroke(), style.shadow()),
                self.animates_text_color().then(|| style.color(id)),
            )
        };

        // Compared against what the field holds, in place: a read that
        // copied the value out would be a copy per layout.
        if let Some(char_count) = self.content.refresh(self.cached_char_count) {
            self.text_replaced(char_count);
        }

        // The declared motions, pointed at what the style now resolves to. The
        // same two properties `Text` animates, from the same list — see
        // `declares_text_style`.
        let new_font_size =
            self.retarget_text_anims(ctx, id, new_color.unwrap_or(Color::WHITE), new_font_size);
        self.retarget_input_anims(ctx, id);

        // Check font properties - only set dirty flag if changed
        if (new_font_size - self.cached_font_size).abs() > f32::EPSILON {
            self.cached_font_size = new_font_size;
            self.measurements_dirty = true;
        }
        if new_font_family != self.cached_font_family {
            self.cached_font_family = new_font_family;
            self.measurements_dirty = true;
        }
        if new_font_weight != self.cached_font_weight {
            self.cached_font_weight = new_font_weight;
            self.measurements_dirty = true;
        }
        if new_font_style != self.cached_font_style {
            self.cached_font_style = new_font_style;
            self.measurements_dirty = true;
        }
        if new_font_features != self.cached_font_features {
            self.cached_font_features = new_font_features;
            self.measurements_dirty = true;
        }
        if new_line_height.key() != self.cached_line_height.key() {
            self.cached_line_height = new_line_height;
            self.measurements_dirty = true;
        }
        if new_letter_spacing.to_bits() != self.cached_letter_spacing.to_bits() {
            self.cached_letter_spacing = new_letter_spacing;
            self.measurements_dirty = true;
        }

        overflow
    }

    /// Advance the blink. The wake for its next change is asked for by `paint`.
    ///
    /// The wake is *scheduled*, not animated, so this answers nothing the loop
    /// could take for a frame. Asking for an animation frame — which is what
    /// this did — pins the loop at 60 fps for a square wave that changes twice
    /// a second, so 113 frames out of 114 repaint the same pixels. A focused
    /// field is the normal state of a lock screen, and that ran all night.
    fn update_cursor_blink(&mut self, tree: &Tree, id: WidgetId) {
        if !self.cached_caret || !has_focus_with_keyboard(tree, id) {
            return;
        }
        let now = tree.frame_instant();
        let period = Duration::from_millis(CURSOR_BLINK_MS);
        if now.duration_since(self.last_cursor_toggle) >= period {
            self.cursor_visible = !self.cursor_visible;
            self.last_cursor_toggle = now;
        }
    }

    /// Reset cursor to visible (called on input)
    /// Restart the caret's blink from the edit that moved it.
    ///
    /// The blink runs on frames and the edit happened on an event, so the
    /// phase starts a loop's input latency earlier than the frame that will
    /// draw it — which shifts the first blink and nothing else. That is the
    /// crossing, made here rather than at each of the callers, which is the
    /// only reason this takes an [`EventInstant`] and not the clock it
    /// measures against.
    fn reset_cursor_blink(&mut self, at: EventInstant) {
        let at = at.as_frame_start();
        self.cursor_visible = true;
        self.last_cursor_toggle = at;
    }

    /// Where a press at `x` puts the cursor: the nearest boundary, moved out
    /// of any cluster it falls inside.
    fn char_index_at_x(&self, x: f32, bounds: Rect) -> usize {
        self.cluster_start(self.nearest_char_index_at_x(x, bounds))
    }

    /// Get character index from x coordinate relative to text start.
    /// Uses cached glyph positions for O(log n) binary search.
    fn nearest_char_index_at_x(&self, x: f32, bounds: Rect) -> usize {
        let text_x = bounds.x;
        // Account for scroll offset
        let relative_x = x - text_x + self.scroll_offset;

        if relative_x <= 0.0 {
            return 0;
        }
        if relative_x >= self.cached_text_width {
            return self.cached_char_count;
        }

        // Binary search on cached glyph positions
        let positions = &self.cached_glyph_positions;
        if positions.is_empty() {
            // Fallback if cache not populated (shouldn't happen after layout)
            let display = self.display_text_cached();
            return char_index_from_x_styled(
                display,
                self.cached_font_size,
                relative_x,
                self.cached_font_family,
                self.cached_font_weight,
                self.cached_font_style,
                self.cached_font_features,
                self.cached_letter_spacing,
            );
        }

        // Find the insertion point using binary search
        let mut left = 0;
        let mut right = positions.len();
        while left < right {
            let mid = (left + right) / 2;
            if positions[mid] < relative_x {
                left = mid + 1;
            } else {
                right = mid;
            }
        }

        // left now points to first position >= relative_x
        // Check if click is closer to the previous character
        if left > 0 && left < positions.len() {
            let prev_x = positions[left - 1];
            let curr_x = positions[left];
            if (relative_x - prev_x) < (curr_x - relative_x) {
                return left - 1;
            }
        }

        left.min(self.cached_char_count)
    }

    /// Keep the scroll within a text that was replaced wholesale: never past
    /// its end, and with its caret in view. Kept as the old text had it, an
    /// emptied field drew its caret and placeholder out of sight (#723). A
    /// scroll already within the text moves no further than the caret needs.
    fn scroll_within_text(&mut self, width: f32) {
        self.update_measurements();
        let visible_width = width - SCROLL_PADDING * 2.0;
        let furthest = (self.cached_text_width - visible_width).max(0.0);
        self.scroll_offset = self.scroll_offset.min(furthest);
        self.ensure_cursor_visible(width);
    }

    /// Ensure the cursor is visible by adjusting scroll offset
    fn ensure_cursor_visible(&mut self, width: f32) {
        // Ensure measurements are up to date
        self.update_measurements();

        let cursor_x = self.cached_width_at_char(self.selection.cursor);
        let visible_width = width - SCROLL_PADDING * 2.0;

        if visible_width <= 0.0 {
            return;
        }

        // If cursor is to the left of visible area, scroll left
        if cursor_x < self.scroll_offset + SCROLL_PADDING {
            self.scroll_offset = (cursor_x - SCROLL_PADDING).max(0.0);
        }
        // If cursor is to the right of visible area, scroll right
        else if cursor_x > self.scroll_offset + visible_width {
            self.scroll_offset = cursor_x - visible_width;
        }

        // Don't scroll past the start
        self.scroll_offset = self.scroll_offset.max(0.0);
    }

    /// Whether the field is refusing edits right now.
    ///
    /// Asked by each of the four functions that write the text, rather than at
    /// the entrance: a keystroke is not the only way in — a middle click pastes
    /// the primary selection straight into `insert_text` — and a guard at one
    /// entrance is a guard the next one does not have. Untracked for the same
    /// reason the clipboard guards are: an event does not wait for a layout, so
    /// a field told to freeze must be frozen for the very next key rather than
    /// for the frame after the next pass.
    fn refuses_edits(&self) -> bool {
        self.readonly.get_or_untracked(false)
    }

    /// Insert text at cursor, replacing any selection
    fn insert_text(&mut self, text: &str, edit: Edit) {
        if self.refuses_edits() {
            return;
        }
        // The field is one line, and a line copied from a terminal brings its
        // line break: removed, as HTML strips newlines from an `<input
        // type=text>`'s value. Wiped, because a paste is often a password, and
        // sized up front so no regrowth frees an unwiped buffer.
        const LINE_BREAKS: [char; 2] = ['\n', '\r'];
        let mut one_line;
        let text = if text.contains(LINE_BREAKS) {
            one_line = Zeroizing::new(String::with_capacity(text.len()));
            one_line.extend(text.split(LINE_BREAKS));
            &one_line
        } else {
            text
        };
        // Nothing to insert over nothing selected is no edit, as in `delete`.
        if text.is_empty() && !self.selection.has_selection() {
            return;
        }
        // Save state before modification
        self.save_to_history(EditType::Insert, edit.at);

        let (start, end) = self.selection.range();
        let rewritten = self.splice(start, end, text);

        self.reset_cursor_blink(edit.at);
        self.follow_edit(rewritten, edit.width);
    }

    /// Delete selected text or character before/after cursor
    fn delete(&mut self, forward: bool, edit: Edit) {
        if self.refuses_edits() {
            return;
        }
        let cursor = self.selection.cursor;
        let (start, end) = if self.selection.has_selection() {
            self.selection.range()
        } else if forward {
            (cursor, self.step(cursor, true))
        } else {
            (self.step(cursor, false), cursor)
        };
        // Nothing to delete is no edit: no history entry, and nothing for
        // `on_change` to hear.
        let mut rewritten = false;
        if start < end {
            self.save_to_history(EditType::Delete, edit.at);
            rewritten = self.splice(start, end, "");
        }
        self.reset_cursor_blink(edit.at);
        self.follow_edit(rewritten, edit.width);
    }

    /// Replace the characters `start..end` with `text`, and put the cursor
    /// after it — or wherever is left of it, when a callback that heard the
    /// edit rewrote the text. Says whether one did.
    fn splice(&mut self, start: usize, end: usize, text: &str) -> bool {
        let (byte_start, byte_end) = self.char_range_to_byte_range(start, end);
        let inserted_char_count = text.chars().count();

        let replaced = self.content.replace(byte_start..byte_end, text);
        // Update cached char count: old - deleted + inserted
        self.cached_char_count = self.cached_char_count - (end - start) + inserted_char_count;
        self.display_text_dirty = true;
        self.measurements_dirty = true;
        self.selection = Selection::new(start + inserted_char_count);
        if let Some(char_count) = replaced {
            self.text_replaced(char_count);
        }
        replaced.is_some()
    }

    /// Bring the caret into view after an edit: within the text as well, when
    /// a callback replaced it, since the text the scroll was for is gone.
    fn follow_edit(&mut self, rewritten: bool, width: f32) {
        if rewritten {
            self.scroll_within_text(width);
        } else {
            self.ensure_cursor_visible(width);
        }
    }

    /// The text was replaced wholesale — read back in layout, restored by an
    /// undo, or rewritten by a callback — and is now `char_count` characters
    /// long.
    fn text_replaced(&mut self, char_count: usize) {
        self.cached_char_count = char_count;
        self.display_text_dirty = true;
        self.measurements_dirty = true;
        // Clamp selection to valid range, and out of any cluster the new
        // text put it inside
        self.selection.cursor = self.cluster_start(self.selection.cursor.min(char_count));
        self.selection.anchor = self.cluster_start(self.selection.anchor.min(char_count));
        self.scroll_fit_pending.set(true);
    }

    /// Move cursor left/right, optionally extending selection
    fn move_cursor(&mut self, direction: i32, extend_selection: bool, word: bool, edit: Edit) {
        let new_pos = if word {
            self.find_word_boundary(self.selection.cursor, direction)
        } else {
            self.step(self.selection.cursor, direction > 0)
        };

        self.selection.cursor = new_pos;
        if !extend_selection {
            self.selection.collapse();
        }
        self.reset_cursor_blink(edit.at);
        self.ensure_cursor_visible(edit.width);
    }

    /// The position one character on from `from`, where a character is what
    /// is drawn as one: an `e` and its combining accent, a flag of two code
    /// points. The arrows, Delete and Backspace all step by it.
    ///
    /// A hidden text steps one `char` at a time, because its mask draws a
    /// bullet for each.
    fn step(&self, from: usize, forward: bool) -> usize {
        if C::HIDDEN {
            return if forward {
                (from + 1).min(self.cached_char_count)
            } else {
                from.saturating_sub(1)
            };
        }
        let byte = self.char_to_byte_index(from);
        self.content.with_text(|text| {
            let mut cursor = GraphemeCursor::new(byte, text.len(), true);
            let boundary = if forward {
                cursor.next_boundary(text, 0)
            } else {
                cursor.prev_boundary(text, 0)
            };
            match boundary {
                Ok(Some(to)) if forward => from + text[byte..to].chars().count(),
                Ok(Some(to)) => from - text[to..byte].chars().count(),
                _ => from,
            }
        })
    }

    /// `at`, or the start of the character as drawn that it falls inside.
    fn cluster_start(&self, at: usize) -> usize {
        if C::HIDDEN {
            return at;
        }
        let byte = self.char_to_byte_index(at);
        let inside = self.content.with_text(|text| {
            GraphemeCursor::new(byte, text.len(), true).is_boundary(text, 0) == Ok(false)
        });
        if inside { self.step(at, false) } else { at }
    }

    /// Where Ctrl+arrow from `start` lands: the end of the word it is in or
    /// the next one going right, the start of the word it is in or the one
    /// before going left, past whatever spaces and punctuation lie between —
    /// or the edge, when there is no word left.
    fn find_word_boundary(&self, start: usize, direction: i32) -> usize {
        let len = self.cached_char_count;

        // Where a hidden text's words end is part of what is hidden, so a
        // word jump goes to the edge, as GTK's password entry does.
        if C::HIDDEN {
            return if direction < 0 { 0 } else { len };
        }

        self.content.with_text(|text| {
            let mut words = word_segments(text)
                .filter_map(|(range, piece)| (piece == Piece::Word).then_some(range));
            if direction < 0 {
                words
                    .take_while(|word| word.start < start)
                    .last()
                    .map_or(0, |word| word.start)
            } else {
                words
                    .find(|word| word.end > start)
                    .map_or(len, |word| word.end)
            }
        })
    }

    /// Extend the selection a drag is making to the pointer at `x`, and say
    /// whether that moved it.
    fn drag_to(&mut self, drag: Drag, x: f32, bounds: Rect) -> bool {
        let before = self.selection;
        match drag {
            Drag::Chars => self.selection.cursor = self.char_index_at_x(x, bounds),
            Drag::Words { start, end } => {
                let (under_start, under_end) = self.word_around(self.char_under_x(x, bounds));
                self.selection = if under_start < start {
                    Selection {
                        anchor: end,
                        cursor: under_start,
                    }
                } else {
                    Selection {
                        anchor: start,
                        cursor: under_end.max(end),
                    }
                };
            }
            Drag::All => {}
        }
        self.selection != before
    }

    /// The character drawn under `x`, rather than the caret position nearest
    /// it: a press on the right half of the last letter of a word is on that
    /// word, not on the space after it.
    fn char_under_x(&self, x: f32, bounds: Rect) -> usize {
        let nearest = self.nearest_char_index_at_x(x, bounds);
        let relative_x = x - bounds.x + self.scroll_offset;
        let starts_past_x = self
            .cached_glyph_positions
            .get(nearest)
            .is_none_or(|&start| start > relative_x);
        let under = if nearest > 0 && starts_past_x {
            nearest - 1
        } else {
            nearest
        };
        under.min(self.cached_char_count.saturating_sub(1))
    }

    /// The piece of the text around `at` that a double click selects, by the
    /// rule Ctrl+arrow moves by, [`word_segments`]: the word it is part of, or
    /// the spaces it is on, or the whole run of punctuation — which Unicode
    /// cuts one mark at a time. All of a hidden text, whose words are part of
    /// what is hidden.
    fn word_around(&self, at: usize) -> (usize, usize) {
        if C::HIDDEN {
            return (0, self.cached_char_count);
        }
        self.content.with_text(|text| {
            let mut run: Option<(Range<usize>, Piece)> = None;
            for (range, piece) in word_segments(text) {
                match &mut run {
                    Some((run, Piece::Punctuation)) if piece == Piece::Punctuation => {
                        run.end = range.end;
                    }
                    Some((run, _)) if run.contains(&at) => break,
                    _ => run = Some((range, piece)),
                }
            }
            run.filter(|(run, _)| run.contains(&at))
                .map_or((at, at), |(run, _)| (run.start, run.end))
        })
    }

    /// Move cursor to start/end
    fn move_to_edge(&mut self, to_start: bool, extend_selection: bool, edit: Edit) {
        self.selection.cursor = if to_start { 0 } else { self.cached_char_count };
        if !extend_selection {
            self.selection.collapse();
        }
        self.reset_cursor_blink(edit.at);
        self.ensure_cursor_visible(edit.width);
    }

    /// Select all text
    fn select_all(&mut self, edit: Edit) {
        self.selection.anchor = 0;
        self.selection.cursor = self.cached_char_count;
        self.reset_cursor_blink(edit.at);
        self.ensure_cursor_visible(edit.width);
    }

    /// Get selected text
    fn get_selected_text(&self) -> Option<String> {
        if self.selection.has_selection() {
            let (start, end) = self.selection.range();
            let (byte_start, byte_end) = self.char_range_to_byte_range(start, end);
            Some(
                self.content
                    .with_text(|text| text[byte_start..byte_end].to_string()),
            )
        } else {
            None
        }
    }

    /// The selection, when it is allowed to leave the widget.
    ///
    /// `None` for a password. What a masked field holds must not reach the
    /// clipboard or the primary selection, and the leak that matters is not
    /// Ctrl+C — it is the primary selection, which an ordinary mouse drag fills
    /// with no keystroke at all, ready for a middle-click anywhere else. GTK4's
    /// `GtkPasswordEntry` refuses to export for the same reason; GTK3 exported
    /// the mask instead, which is a row of bullets that is no use to paste.
    ///
    /// Pasting *into* the field stays allowed. Blocking that is the security
    /// theatre banking sites are mocked for: it stops password managers, not
    /// attackers, and pushes people towards passwords they can type.
    fn exportable_selection(&self) -> Option<String> {
        if C::HIDDEN {
            return None;
        }
        self.get_selected_text()
    }

    /// Copy selected text to clipboard
    fn copy_selection(&self) {
        if let Some(text) = self.exportable_selection() {
            clipboard_copy(&text);
        }
    }

    /// Cut selected text (copy and delete)
    fn cut_selection(&mut self, edit: Edit) {
        // A cut that cannot copy is not a cut. Refusing the gesture outright is
        // what GtkPasswordEntry does, and it keeps Ctrl+X from quietly becoming
        // a delete while the user believes the clipboard was filled.
        if C::HIDDEN {
            return;
        }
        if self.selection.has_selection() {
            self.copy_selection();
            self.delete(false, edit); // Delete the selection
        }
    }

    /// Ask for a paste. The text comes back as `Event::Pasted`, once the
    /// application that owns the selection has answered.
    fn paste(&self, kind: SelectionKind, id: WidgetId) {
        if !self.refuses_edits() {
            paste_into(kind, id);
        }
    }

    /// Save current state to history (call before making changes)
    fn save_to_history(&mut self, edit_type: EditType, at: EventInstant) {
        if let Some(entry) = self.current_history_entry() {
            self.history.push(entry, edit_type, at);
        }
    }

    /// Get current state as a history entry, where the text allows one.
    fn current_history_entry(&self) -> Option<HistoryEntry> {
        Some(HistoryEntry {
            text: self.content.snapshot()?,
            cursor: self.selection.cursor,
            anchor: self.selection.anchor,
        })
    }

    /// Undo the last change
    fn undo(&mut self, edit: Edit) {
        if self.refuses_edits() {
            return;
        }
        let Some(current) = self.current_history_entry() else {
            return;
        };
        if let Some(previous) = self.history.undo(current) {
            self.restore(previous, edit);
        }
    }

    /// Redo the last undone change
    fn redo(&mut self, edit: Edit) {
        if self.refuses_edits() {
            return;
        }
        let Some(current) = self.current_history_entry() else {
            return;
        };
        if let Some(next) = self.history.redo(current) {
            self.restore(next, edit);
        }
    }

    /// Put back a state from the history.
    fn restore(&mut self, entry: HistoryEntry, edit: Edit) {
        let whole = self.content.with_text(str::len);
        let replaced = self.content.replace(0..whole, &entry.text);
        self.selection.cursor = entry.cursor;
        self.selection.anchor = entry.anchor;
        self.text_replaced(replaced.unwrap_or_else(|| entry.text.chars().count()));
        self.history.reset_coalescing();
        self.reset_cursor_blink(edit.at);
        self.scroll_within_text(edit.width);
    }

    /// Handle key down event
    fn handle_key(
        &mut self,
        id: WidgetId,
        key: &Key,
        ctrl: bool,
        shift: bool,
        edit: Edit,
    ) -> EventResponse {
        // What the *answer* is for a key a read-only field will not use — the
        // refusal itself is at the four writers, which is what makes it hold
        // for the middle-click paste as well. `Ignored` rather than `Handled`,
        // because a keystroke this field will not use is a keystroke somebody
        // else may: Qt's read-only line edit ignores them for the same reason.
        if mutates(key, ctrl) && self.refuses_edits() {
            return EventResponse::Ignored;
        }
        match key {
            Key::Backspace => {
                self.delete(false, edit);
                EventResponse::Handled
            }
            Key::Delete => {
                self.delete(true, edit);
                EventResponse::Handled
            }
            Key::Enter => {
                if let Some(char_count) = self.content.submit() {
                    self.text_replaced(char_count);
                    self.scroll_within_text(edit.width);
                }
                EventResponse::Handled
            }
            Key::Left => {
                if !shift && self.selection.has_selection() {
                    // Collapse to start of selection
                    let (start, _) = self.selection.range();
                    self.selection = Selection::new(start);
                    self.reset_cursor_blink(edit.at);
                } else {
                    self.move_cursor(-1, shift, ctrl, edit);
                }
                EventResponse::Handled
            }
            Key::Right => {
                if !shift && self.selection.has_selection() {
                    // Collapse to end of selection
                    let (_, end) = self.selection.range();
                    self.selection = Selection::new(end);
                    self.reset_cursor_blink(edit.at);
                } else {
                    self.move_cursor(1, shift, ctrl, edit);
                }
                EventResponse::Handled
            }
            Key::Home => {
                self.move_to_edge(true, shift, edit);
                EventResponse::Handled
            }
            Key::End => {
                self.move_to_edge(false, shift, edit);
                EventResponse::Handled
            }
            Key::Char(c) => {
                if ctrl {
                    match c.to_ascii_lowercase() {
                        'a' => {
                            self.select_all(edit);
                            EventResponse::Handled
                        }
                        'c' => {
                            self.copy_selection();
                            EventResponse::Handled
                        }
                        'x' => {
                            self.cut_selection(edit);
                            EventResponse::Handled
                        }
                        'v' => {
                            self.paste(SelectionKind::Clipboard, id);
                            EventResponse::Handled
                        }
                        'z' => {
                            // Ctrl+Shift+Z = redo, Ctrl+Z = undo
                            if shift {
                                self.redo(edit);
                            } else {
                                self.undo(edit);
                            }
                            EventResponse::Handled
                        }
                        'y' => {
                            // Ctrl+Y = redo
                            self.redo(edit);
                            EventResponse::Handled
                        }
                        _ => EventResponse::Ignored,
                    }
                } else if !c.is_control() {
                    // Encoded on the stack: a `String` per keystroke is a
                    // heap copy of every character of a password.
                    self.insert_text(c.encode_utf8(&mut [0; 4]), edit);
                    EventResponse::Handled
                } else {
                    EventResponse::Ignored
                }
            }
            _ => EventResponse::Ignored,
        }
    }
}

/// Whether this keystroke would change the text.
///
/// Only decides what a read-only field *answers* — the edit is already refused
/// at the writers — so a key missing from this list is a key answered
/// `Handled` that changes nothing, rather than a hole.
fn mutates(key: &Key, ctrl: bool) -> bool {
    match key {
        Key::Backspace | Key::Delete => true,
        Key::Char(c) if ctrl => matches!(c.to_ascii_lowercase(), 'x' | 'v' | 'z' | 'y'),
        Key::Char(c) => !c.is_control(),
        _ => false,
    }
}

impl<C: Content> Stateful for TextInput<C> {
    type Style = TextStyle;
    type PressedStyle = TextStyle;

    fn push_state_style(&mut self, when: StateWhen, style: TextStyle) {
        self.states.push((when, style));
    }
}

crate::widgets::text_style::declares_text_style!(impl[C: Content] TextInput<C>, text_style, text_anims);

/// The field's own furniture: the caret, the selection band and the
/// placeholder.
///
/// Inherent, and only here, because a field is the only widget that draws any
/// of it. A caret colour on a `Text` would be a property nothing reads, and a
/// container declares nothing about the text inside it.
impl<C: Content> TextInput<C> {
    fn input_style_mut(&mut self) -> &mut InputStyle {
        self.input_style.get_or_insert_with(Box::default)
    }

    /// Point the declared caret, band and placeholder motions at what is now
    /// declared, and ask for the frame that moves them.
    fn retarget_input_anims(&mut self, ctx: &mut LayoutCtx, id: WidgetId) {
        let (Some(anims), Some(declared)) =
            (self.input_anims.as_deref_mut(), self.input_style.as_deref())
        else {
            return;
        };
        let now = ctx.tree_ref().frame_instant();
        if anims.retarget(ctx, declared, now) {
            request_job(id, JobRequest::Animation(RequiredJob::Paint));
        }
    }

    /// Move them on, ask for the paint their new values need, and answer
    /// whether they want the next frame.
    fn advance_input_anims(&mut self, tree: &Tree, id: WidgetId) -> bool {
        let Some(anims) = self.input_anims.as_deref_mut() else {
            return false;
        };
        if anims.advance(tree.frame_instant()) {
            request_job(id, JobRequest::Paint);
        }
        anims.is_animating()
    }

    /// Colour of the caret, and how it moves.
    pub fn cursor_color<M>(mut self, color: impl IntoAnimated<Color, M>) -> Self {
        self.input_style_mut().cursor_color =
            declare(&mut self.input_anims, color, |a: &mut InputAnims| {
                &mut a.cursor_color
            });
        self
    }

    /// Colour of the selection band behind the selected glyphs, and how it
    /// moves.
    pub fn selection_color<M>(mut self, color: impl IntoAnimated<Color, M>) -> Self {
        self.input_style_mut().selection_color =
            declare(&mut self.input_anims, color, |a: &mut InputAnims| {
                &mut a.selection_color
            });
        self
    }

    /// Colour of the placeholder, and how it moves.
    pub fn placeholder_color<M>(mut self, color: impl IntoAnimated<Color, M>) -> Self {
        self.input_style_mut().placeholder_color =
            declare(&mut self.input_anims, color, |a: &mut InputAnims| {
                &mut a.placeholder_color
            });
        self
    }
}

impl<C: Content> Widget for TextInput<C> {
    /// A field is a place Tab stops at. It has no children to register.
    fn register_children(&mut self, tree: &mut Tree, id: WidgetId) {
        tree.make_tab_stop(id);
    }

    fn advance_animations(&mut self, tree: &mut Tree, id: WidgetId) -> bool {
        self.update_cursor_blink(tree, id);
        let animating = self.advance_text_anims(tree, id);
        let furnishing = self.advance_input_anims(tree, id);
        animating || furnishing
    }

    fn layout(&mut self, ctx: &mut LayoutCtx, constraints: Constraints) -> Size {
        let id = ctx.id();
        // Text inputs are never relayout boundaries
        ctx.tree().set_relayout_boundary(id, false);

        // Refresh cached values from reactive properties. The reads belong to
        // this layout, which is the scope the call was made inside.
        let overflow = self.refresh(ctx, id);
        ctx.tree().set_own_paint_reach(id, overflow);

        // Update measurement cache (has internal dirty check)
        self.update_measurements();

        // Use cached text width for sizing (TextMeasurer caches the actual measurement)
        // Use previous height from tree to maintain stable sizing
        let prev_height = ctx
            .tree_ref()
            .cached_size(id)
            .map(|s| s.height)
            .unwrap_or(0.0);
        let height = self.cached_line_box.max(prev_height);

        // Text inputs should fill available width (like HTML input elements)
        // Use max_width if available, otherwise fall back to measured width
        let width = if constraints.max_width.is_finite() && constraints.max_width > 0.0 {
            constraints.max_width
        } else {
            self.cached_text_width.max(100.0) // Minimum 100px if unconstrained
        };

        let size = Size::new(
            width.max(constraints.min_width).min(constraints.max_width),
            height
                .max(constraints.min_height)
                .min(constraints.max_height),
        );

        // Measured now that the width is known, against the text it holds now.
        if self.scroll_fit_pending.get() {
            self.scroll_within_text(size.width);
        }

        if let Some(widget_ref) = self.widget_ref {
            register_widget_ref(id, widget_ref);
        }

        // Here rather than at construction because focus needs the tree, and
        // this is the first moment the input is in one — the same reason Flutter
        // makes you wait for a post-frame callback to request focus by hand.
        if self.autofocus_pending {
            self.autofocus_pending = false;
            offer_autofocus(ctx.tree(), id);
        }

        size
    }

    fn paint(&self, ctx: &mut PaintContext) {
        let (tree, id) = (ctx.tree(), ctx.id());
        // Draw in LOCAL coordinates (0,0 is widget origin)
        // Parent Container sets position transform
        let bounds = tree.get_bounds(id).unwrap_or_default();
        // Every layout of this pass has fitted the scroll by now; the last
        // one, at the width drawn here, is the one that holds.
        self.scroll_fit_pending.set(false);
        let display = self.display_text_cached();
        let is_focused = has_focus(id);

        // Read inside the scope the framework opened around this call, so a
        // change to one repaints this input and nothing else.
        let (text_color, selection_color, cursor_color, stroke, shadow, placeholder) = {
            let style = self.resolved_text_style(tree, id);
            let input = self.resolved_input_style();
            let anims = self.input_anims.as_deref();
            let text_color = get_animated_value(
                self.text_anims.as_ref().and_then(|a| a.color.as_ref()),
                || style.color(id),
            );
            // Only when there is nothing to show instead. Read inside the
            // tracking scope like every other paint input, so a prompt that
            // changes repaints the field.
            // The emptiness test first: reading the prop clones the prompt out
            // and subscribes to it, and a field with content shows no prompt —
            // so doing it the other way round allocates a `String` per paint
            // and repaints a field for a prompt it is not displaying.
            let placeholder = (self.cached_char_count == 0)
                .then(|| self.placeholder.get())
                .flatten()
                .map(|placeholder| {
                    let quieter = text_color.with_alpha(text_color.a * PLACEHOLDER_ALPHA);
                    let color = get_animated_value(
                        anims.and_then(|a| a.placeholder_color.as_ref()),
                        || input.placeholder_color.get_or(quieter),
                    );
                    (placeholder, color)
                });
            (
                text_color,
                get_animated_value(anims.and_then(|a| a.selection_color.as_ref()), || {
                    input
                        .selection_color
                        .get_or(Color::rgba(0.4, 0.6, 1.0, 0.4))
                }),
                // The caret defaults to the text colour: an input that
                // only sets `text_color` should not sprout a blue cursor.
                get_animated_value(anims.and_then(|a| a.cursor_color.as_ref()), || {
                    input.cursor_color.get_or(text_color)
                }),
                style.stroke(),
                style.shadow(),
                placeholder,
            )
        };

        // The text scrolls horizontally under a fixed viewport, so whatever
        // slid past either edge has to be cut at the widget's bounds.
        //
        // Horizontally only: the vertical axis never scrolls, and closing it
        // would trim descenders and any glyph stroke or shadow, which the
        // viewport is not meant to touch. One em of slack each way is past
        // anything a single line can reach.
        let slack = self.cached_font_size;
        ctx.set_clip_rect(Rect::new(
            0.0,
            -slack,
            bounds.width,
            bounds.height + slack * 2.0,
        ));

        // Draw selection highlight if focused and has selection (LOCAL coords)
        if is_focused && self.selection.has_selection() {
            let (start, end) = self.selection.range();
            let start_x = self.cached_width_at_char(start) - self.scroll_offset;
            let end_x = self.cached_width_at_char(end) - self.scroll_offset;

            let selection_rect = Rect::new(start_x, 0.0, end_x - start_x, bounds.height);
            ctx.draw_rounded_rect(selection_rect, selection_color, 0.0);
        }

        // Draw text with scroll offset (LOCAL coords)
        let text_bounds = Rect::new(
            -self.scroll_offset,
            0.0,
            self.cached_text_width.max(bounds.width),
            bounds.height,
        );
        // The placeholder stands in for the text, never beside it: it is only
        // resolved when the value is empty, so there is nothing to overlap.
        let (drawn, drawn_color) = match &placeholder {
            Some((text, color)) => (text.as_str(), *color),
            None => (display, text_color),
        };
        ctx.draw_text_decorated(
            drawn,
            text_bounds,
            drawn_color,
            self.cached_font_size,
            self.cached_font_family,
            self.cached_font_weight,
            self.cached_font_style,
            self.cached_font_features,
            self.cached_line_height,
            self.cached_letter_spacing,
            crate::widgets::TextAlign::Start,
            stroke,
            shadow,
            // One line, laid out with no width: a field scrolls, it never wraps.
            Some(crate::renderer::LineFit::wrapping(None)),
        );

        // The caret, and the wake that keeps it blinking.
        //
        // `self.caret` gates the *drawing*, not only the blink: stopping the blink
        // leaves `cursor_visible` at whatever it last was — true, from the
        // constructor — and a field asked for no caret got a permanent one.
        // Not while the surface is without the keyboard: the field keeps the
        // focus then, and a caret blinking in it would say keys go there.
        if self.cached_caret && has_focus_with_keyboard(tree, id) {
            // The toggle happens in `advance_animations`, and this is what asks
            // for the wake that runs it. It has to be here, not at the moment
            // focus arrives: focus comes from a click, from `autofocus`, or from
            // `WidgetRef::focus()`, and all three only queue a repaint. Asking
            // from the repaint covers every one of them, and covers the half of
            // the cycle where the caret is hidden and there is nothing to draw.
            request_job_at(
                id,
                JobRequest::Animation(RequiredJob::Paint),
                // A deadline the loop compares against the wall clock, so it
                // leaves the frame's sequence here.
                (self.last_cursor_toggle + Duration::from_millis(CURSOR_BLINK_MS)).into_inner(),
            );

            if self.cursor_visible {
                let cursor_x =
                    self.cached_width_at_char(self.selection.cursor) - self.scroll_offset;
                let cursor_rect = Rect::new(
                    cursor_x,
                    0.0,
                    1.5, // cursor width
                    bounds.height,
                );
                ctx.draw_rounded_rect(cursor_rect, cursor_color, 0.0);
            }
        }
    }

    fn event(&mut self, tree: &mut Tree, id: WidgetId, event: &Event) -> EventResponse {
        // When this event happened, which every edit below is timed against —
        // the undo-coalescing window and the caret restarting on input.
        let edit = Edit {
            width: tree.get_bounds(id).unwrap_or_default().width,
            at: tree.event_instant(),
        };
        // Get bounds from Tree for hit testing
        let bounds = tree.get_bounds(id).unwrap_or_default();

        let pointed_at = bounds.contains_at(event.coords());
        if pointed_at {
            tree.point_shows_cursor(self.cursor);
        }

        match event {
            Event::MouseDown {
                at: Some(at),
                button,
                count,
                ..
            } if bounds.contains(at.x, at.y) && *button == MouseButton::Left => {
                // Focus, then repaint to show the caret where the click landed.
                // The blink schedules its own next wake from `paint`.
                request_focus(tree, id);
                request_job(id, JobRequest::Paint);

                let drag = match count {
                    1 => {
                        self.selection = Selection::new(self.char_index_at_x(at.x, bounds));
                        Drag::Chars
                    }
                    2 => {
                        let (start, end) = self.word_around(self.char_under_x(at.x, bounds));
                        self.selection = Selection {
                            anchor: start,
                            cursor: end,
                        };
                        Drag::Words { start, end }
                    }
                    _ => {
                        self.select_all(edit);
                        Drag::All
                    }
                };
                self.drag = Some(drag);
                self.reset_cursor_blink(edit.at);
                self.ensure_cursor_visible(bounds.width);

                return EventResponse::Handled;
            }
            // Matched whether or not it has a position, because the two
            // halves want different answers: a move with no position is over
            // nothing, so the hover below has to fall — but it says nothing
            // about where a selection has got to, so the drag keeps what it
            // had rather than being dragged to the start of the line.
            Event::MouseMove { at, .. } => {
                if pointed_at && !self.is_hovered {
                    self.is_hovered = true;
                    self.hover.set(true);
                } else if !pointed_at {
                    self.release_pointer();
                }

                if let Some(at) = at
                    && let Some(drag) = self.drag
                {
                    if self.drag_to(drag, at.x, bounds) {
                        self.ensure_cursor_visible(bounds.width);
                        request_job(id, JobRequest::Paint);
                    }
                    return EventResponse::Handled;
                }
            }
            Event::MouseUp { button, .. }
                if *button == MouseButton::Left && self.drag.is_some() =>
            {
                self.drag = None;
                // Select-to-copy: a completed mouse selection becomes the
                // primary selection (middle-click paste elsewhere)
                if let Some(text) = self.exportable_selection() {
                    primary_copy(&text);
                }
                return EventResponse::Handled;
            }
            Event::MouseDown {
                at: Some(at),
                button,
                ..
            } if bounds.contains(at.x, at.y) && *button == MouseButton::Middle => {
                // Middle-click paste from the primary selection
                request_focus(tree, id);
                let char_index = self.char_index_at_x(at.x, bounds);
                self.selection = Selection::new(char_index);
                self.paste(SelectionKind::Primary, id);
                self.reset_cursor_blink(edit.at);
                request_job(id, JobRequest::Paint);
                return EventResponse::Handled;
            }
            // A press inside a field that holds the keyboard is the field's,
            // whatever the button pressed. The dispatcher takes the focus off a
            // press nobody claimed, and the arms above claim only left and
            // middle — so a right press on the caret used to blur the very
            // field it landed on.
            //
            // Said on the tree rather than by returning `Handled`, which also
            // means consumed: a row wrapping the field declaring `on_right_click`
            // never saw the press, and whether it fired depended on where the
            // keyboard was. The same conflation as #308, one widget over.
            Event::MouseDown { at: Some(at), .. }
                if has_focus(id) && bounds.contains(at.x, at.y) =>
            {
                tree.keep_the_focus_this_press_landed_on();
            }
            // A key is only ever routed to the field with the focus.
            Event::KeyDown { key, modifiers, .. } => {
                let response = self.handle_key(id, key, modifiers.ctrl, modifiers.shift, edit);
                if response == EventResponse::Handled {
                    request_job(id, JobRequest::Paint);
                }
                return response;
            }
            // Inserted at the caret as it is now, which is where it was asked
            // for unless the user moved it while the answer was on its way.
            Event::Pasted(text) => {
                self.insert_text(text.as_str(), edit);
                request_job(id, JobRequest::Paint);
                return EventResponse::Handled;
            }
            // The surface losing the keyboard keeps the focus here, and the
            // caret goes until it is back; see `has_focus_with_keyboard`.
            Event::FocusOut if has_focus(id) => {
                self.drag = None;
                request_job(id, JobRequest::Paint);
            }
            Event::FocusIn if has_focus(id) => {
                self.reset_cursor_blink(edit.at);
                request_job(id, JobRequest::Paint);
            }
            Event::MouseLeave => {
                // A selection drag survives the pointer leaving the *field* —
                // that is how you select past its edge, and `release_pointer`
                // above is called for it. It must not survive the pointer
                // leaving the *surface*, because nothing out there will ever
                // deliver the release that ends it: the drag would then extend
                // on the next move that arrived, with no button held. A touch
                // gesture the compositor cancels is how that now happens.
                self.drag = None;
                self.release_pointer();
            }
            _ => {}
        }

        // A point on the field that it did not take is still on the field:
        // what it covers is not under the point, and the I-beam it showed
        // must not be overwritten by a widget beneath it (#636).
        if pointed_at {
            EventResponse::Hit
        } else {
            EventResponse::Ignored
        }
    }
}

/// Create a text input widget with two-way signal binding.
///
/// Changes made in the text input will be written back to the signal.
/// ```no_run
/// # use guido::prelude::*;
/// let username = create_signal(String::new());
/// text_input(username);
/// ```
pub fn text_input(signal: RwSignal<String>) -> TextInput {
    TextInput::new(signal)
}

/// Create a password field over `password`.
///
/// The field reads and edits the [`Secret`](crate::Secret) the [`Password`] holds, in place,
/// and draws one [`mask_char`](TextInput::mask_char) per character. Nothing
/// about the text is copied: there is no undo history, nothing can be copied
/// or cut out of it, and [`on_submit`](TextInput::<Masked>::on_submit) is told
/// of Enter and reaches the secret through the `Password`.
/// [`reveal`](TextInput::reveal) shows the text, at the cost it documents.
///
/// ```no_run
/// # use guido::prelude::*;
/// let password = create_password();
/// let busy = create_signal(false);
///
/// password_input(password)
///     .placeholder("Password")
///     .readonly(busy)
///     .on_submit(move || {
///         busy.set(true);
///         // Moved out, and the field is empty; dropping it wipes it.
///         let secret: Secret = password.take();
///         # let _ = secret;
///     });
///
/// // Wiped in place, for instance after an idle timeout.
/// password.clear();
/// ```
pub fn password_input(password: Password) -> PasswordInput {
    TextInput::new_password(password)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use crate::jobs::JobType;
    use crate::jobs::{clear_pending_jobs, clear_scheduled_jobs, next_deadline, queued_job_types};
    use crate::layout::Constraints;
    use crate::reactive::create_signal;
    use crate::widgets::PointerKind;

    /// A move with no position says nothing about where a drag has got to.
    ///
    /// A pointer event that has descended into a subtree collapsed to nothing
    /// arrives without a position (#227), and the arm that extends a selection
    /// has to leave it alone rather than read the absence as an origin — which
    /// is what an earlier attempt's far-away sentinel did, putting the cursor
    /// at index 0 for as long as the box was closed.
    ///
    /// A guard rather than a fix: the shape that ships already holds this,
    /// because the drag branch asks for a position before it moves anything.
    /// What it guards against is somebody restoring the unwrap — the `None`
    /// arriving here is indistinguishable from a click at the origin the
    /// moment it is given a default.
    #[test]
    fn a_move_with_no_position_leaves_the_selection_where_it_was() {
        let mut tree = crate::tree::Tree::new();
        // An id with no bounds: the drag branch does not consult them — that
        // is what lets a selection continue past the edge of the field — so
        // the empty rect is exactly the right stand-in here.
        let id = tree.register(Box::new(crate::widgets::container()));

        let text = create_signal(String::from("hello world"));
        let mut input = text_input(text);
        input.selection = Selection {
            anchor: 2,
            cursor: 7,
        };
        input.drag = Some(Drag::Chars);

        let moved_to = Event::mouse_move(60.0, 5.0);
        Widget::event(&mut input, &mut tree, id, &moved_to);
        let dragged = input.selection.cursor;
        assert_ne!(
            dragged, 7,
            "a positioned move has to extend the selection, or this test is \
             asserting against a drag that was never running"
        );

        Widget::event(
            &mut input,
            &mut tree,
            id,
            &Event::MouseMove {
                at: None,
                pointer: PointerKind::Mouse,
                recheck: false,
            },
        );
        assert_eq!(
            (input.selection.anchor, input.selection.cursor),
            (2, dragged),
            "and one with no position leaves it exactly where it was"
        );
    }

    /// Two keystrokes inside the window are one undo, and two outside it are
    /// two — which is what `HISTORY_COALESCE_MS` promises and nothing could
    /// ask before.
    ///
    /// The window is half a second. A test that wanted to stand on either side
    /// of it had to sleep for real, so the far side cost five seconds of wall
    /// clock and the near side was a race against how long the assertions took.
    /// Both moments are named now.
    #[test]
    fn the_coalescing_window_has_two_sides_and_they_can_both_be_asked_about() {
        let entry = |text: &str| HistoryEntry {
            text: text.to_string(),
            cursor: text.chars().count(),
            anchor: text.chars().count(),
        };

        let inside = {
            let t0: EventInstant = Instant::now().into();
            let mut history = History::new();
            history.push(entry("a"), EditType::Insert, t0);
            history.push(
                entry("ab"),
                EditType::Insert,
                t0 + Duration::from_millis(50),
            );
            history.undo_stack.len()
        };
        assert_eq!(
            inside, 1,
            "two keystrokes fifty milliseconds apart are one thing to undo"
        );

        let outside = {
            let t0: EventInstant = Instant::now().into();
            let mut history = History::new();
            history.push(entry("a"), EditType::Insert, t0);
            history.push(entry("ab"), EditType::Insert, t0 + Duration::from_secs(5));
            history.undo_stack.len()
        };
        assert_eq!(
            outside, 2,
            "and five seconds apart they are two, because the sentence in \
             between was a different thought"
        );
    }

    /// A field inside a container, laid out from the container, focused.
    ///
    /// The container is what makes these tests about *reactivity* rather than
    /// about plumbing. A `TextInput` re-runs its own layout on every call, so a
    /// value read without tracking still reaches a second direct `layout(..)`
    /// and the test passes while nothing subscribes. A container takes its
    /// unchanged-constraints early-out and never asks its children again, so
    /// the second pass reaches the field only if the write marked it.
    fn field_in_container(input: impl Widget + 'static) -> (Tree, WidgetId, WidgetId) {
        clear_pending_jobs();
        clear_scheduled_jobs();
        crate::reactive::focus::clear_focus();

        let mut tree = Tree::new();
        let root = tree.register(Box::new(crate::widgets::container().child(input)));
        tree.with_widget_mut(root, |w, id, t| w.register_children(t, id));
        let id = tree.get_children(root)[0];
        relayout(&mut tree, root);
        request_focus(&tree, id);
        clear_pending_jobs();
        (tree, root, id)
    }

    /// Re-lay out from `root` after draining the jobs a signal write queued.
    ///
    /// The drain is what turns a write into `needs_layout` on the widget that
    /// read it; without it the second pass measures the cache.
    fn relayout(tree: &mut Tree, root: WidgetId) {
        crate::jobs::pump_and_layout(tree, root, Constraints::new(0.0, 0.0, 200.0, 40.0));
    }

    /// Put the caret at the end, which is where its x becomes a measurement of
    /// the displayed text rather than a constant zero.
    fn caret_to_end(tree: &mut Tree, id: WidgetId) {
        key(tree, id, Key::End, false);
    }

    /// Press one key on the field, with or without shift.
    fn key(tree: &mut Tree, id: WidgetId, key: Key, shift: bool) {
        tree.with_widget_mut(id, |w, wid, t| {
            w.event(
                t,
                wid,
                &Event::KeyDown {
                    key,
                    modifiers: crate::widgets::widget::Modifiers {
                        shift,
                        ..Default::default()
                    },
                    repeat: false,
                },
            )
        });
    }

    /// A frame at a named instant: laid out from `id`, then painted.
    ///
    /// Named because an eased value is a function of how long it has been
    /// running, and a test that let the clock decide would assert on whatever
    /// the machine managed between two calls.
    fn painted_at(tree: &mut Tree, id: WidgetId, at: Instant) -> crate::renderer::RenderNode {
        tree.set_frame_instant(Some(at));
        relayout(tree, id);
        let node = paint_once(tree, id);
        tree.set_frame_instant(None);
        node
    }

    /// The colour and size the field drew its glyphs at, on a frame at a named
    /// instant.
    fn drawn_text(tree: &mut Tree, id: WidgetId, at: std::time::Instant) -> Option<(Color, f32)> {
        fn find(node: &crate::renderer::RenderNode) -> Option<(Color, f32)> {
            for cmd in &node.commands {
                if let crate::renderer::DrawCommand::Text {
                    color, font_size, ..
                } = &**cmd
                {
                    return Some((*color, *font_size));
                }
            }
            node.children.iter().find_map(|child| find(child))
        }
        find(&painted_at(tree, id, at))
    }

    /// Every rectangle the field draws. Focused with no selection, the caret is
    /// the only one there can be, and its x is where the displayed text ends.
    fn drawn_rects(tree: &mut Tree, id: WidgetId) -> Vec<crate::widgets::Rect> {
        fn collect(node: &crate::renderer::RenderNode, out: &mut Vec<crate::widgets::Rect>) {
            for cmd in &node.commands {
                if let crate::renderer::DrawCommand::RoundedRect { rect, .. } = &**cmd {
                    out.push(*rect);
                }
            }
            for child in &node.children {
                collect(child, out);
            }
        }
        let mut out = Vec::new();
        collect(&paint_once(tree, id), &mut out);
        out
    }

    /// A password is drawn as its mask, never as its text.
    ///
    /// Read off the caret's x, which sits at the end of the *displayed* text:
    /// bullets and `iiii` are different widths in any font, so the assertion
    /// does not depend on which one is installed — only that they differ.
    #[test]
    fn a_password_is_drawn_as_its_mask() {
        let password = crate::reactive::create_password();
        password.set(Secret::from("iiiiiiii".to_owned()));
        let (mut tree, _, id) = field_in_container(password_input(password));
        caret_to_end(&mut tree, id);
        let masked = drawn_rects(&mut tree, id);
        assert_eq!(masked.len(), 1, "the caret, and nothing else");

        let (mut tree, _, id) =
            field_in_container(text_input(create_signal("iiiiiiii".to_owned())));
        caret_to_end(&mut tree, id);
        let plain = drawn_rects(&mut tree, id);

        assert_ne!(
            masked[0].x, plain[0].x,
            "the password field drew its text rather than its mask"
        );
    }

    /// A field is one line however long its value: it draws its text with a
    /// fit of no width, which never wraps. Drawn without a fit, a text wraps
    /// at its box, and a value wider than the field would break onto lines.
    #[test]
    fn a_field_draws_its_value_on_one_line() {
        let (mut tree, _, id) = field_in_container(text_input(create_signal(
            "a value far longer than any narrow field could hold".to_owned(),
        )));
        fn fits(
            node: &crate::renderer::RenderNode,
            out: &mut Vec<Option<crate::renderer::LineFit>>,
        ) {
            for cmd in &node.commands {
                if let crate::renderer::DrawCommand::Text { fit, .. } = &**cmd {
                    out.push(*fit);
                }
            }
            node.children.iter().for_each(|c| fits(c, out));
        }
        let mut drawn = Vec::new();
        fits(&paint_once(&mut tree, id), &mut drawn);
        assert!(!drawn.is_empty(), "the field drew its value");
        for fit in drawn {
            assert_eq!(
                fit,
                Some(crate::renderer::LineFit::wrapping(None)),
                "a field never wraps"
            );
        }
    }

    /// Every text a subtree drew.
    fn drawn_strings(tree: &mut Tree, id: WidgetId) -> Vec<String> {
        fn collect(node: &crate::renderer::RenderNode, out: &mut Vec<String>) {
            for cmd in &node.commands {
                if let crate::renderer::DrawCommand::Text { text, .. } = &**cmd {
                    out.push(text.to_string());
                }
            }
            for child in &node.children {
                collect(child, out);
            }
        }
        let mut out = Vec::new();
        collect(&paint_once(tree, id), &mut out);
        out
    }

    /// The application fills and wipes the field through the handle, outside
    /// any event, and the field follows on its next layout — which the write
    /// asks for, because the layout read the password.
    #[test]
    fn a_password_written_from_outside_reaches_the_field() {
        let password = crate::reactive::create_password();
        let (mut tree, root, id) = field_in_container(password_input(password).mask_char('*'));

        password.set(Secret::from("abc".to_owned()));
        relayout(&mut tree, root);
        assert_eq!(drawn_strings(&mut tree, id), ["***"]);

        password.clear();
        relayout(&mut tree, root);
        assert!(
            drawn_strings(&mut tree, id).is_empty(),
            "the mask outlived the text"
        );
    }

    /// A write to the bound signal from outside reaches the field on its next
    /// layout.
    #[test]
    fn a_plain_field_follows_its_signal() {
        let value = create_signal("abc".to_owned());
        let (mut tree, root, id) = field_in_container(text_input(value));
        assert_eq!(drawn_strings(&mut tree, id), ["abc"]);

        value.set("xyz".to_owned());
        relayout(&mut tree, root);
        assert_eq!(drawn_strings(&mut tree, id), ["xyz"]);
    }

    /// Enter takes the text with it, and the field says so.
    #[test]
    fn a_submit_empties_what_the_field_draws() {
        let password = crate::reactive::create_password();
        password.set(Secret::from("abc".to_owned()));
        let (mut tree, root, id) = field_in_container(
            password_input(password)
                .mask_char('*')
                .on_submit(move || drop(password.take())),
        );
        assert_eq!(drawn_strings(&mut tree, id), ["***"]);

        tree.with_widget_mut(id, |w, wid, t| {
            w.event(
                t,
                wid,
                &Event::KeyDown {
                    key: Key::Enter,
                    modifiers: Default::default(),
                    repeat: false,
                },
            )
        });
        relayout(&mut tree, root);
        assert!(
            drawn_strings(&mut tree, id).is_empty(),
            "the mask outlived the text"
        );
    }

    /// Where the field drew each of its texts, the placeholder included.
    fn drawn_text_x(tree: &mut Tree, id: WidgetId) -> Vec<(String, f32)> {
        fn collect(node: &crate::renderer::RenderNode, out: &mut Vec<(String, f32)>) {
            for cmd in &node.commands {
                if let crate::renderer::DrawCommand::Text { text, rect, .. } = &**cmd {
                    out.push((text.to_string(), rect.x));
                }
            }
            for child in &node.children {
                collect(child, out);
            }
        }
        let mut out = Vec::new();
        collect(&paint_once(tree, id), &mut out);
        out
    }

    /// A field typed past its width and then cleared by its own submit draws
    /// its caret and its placeholder from its start, not where the old text
    /// had scrolled them, out of sight (#723). The clear reaches the field on
    /// the layout the write schedules, which only these tests can pump.
    #[test]
    fn a_field_cleared_by_its_submit_draws_its_caret_and_placeholder_in_view() {
        let value = create_signal(String::new());
        let (mut tree, root, id) = field_in_container(
            text_input(value)
                .placeholder("Search")
                .on_submit(move |_| value.set(String::new())),
        );
        for _ in 0..80 {
            key(&mut tree, id, Key::Char('a'), false);
        }
        assert!(
            drawn_rects(&mut tree, id)[0].x > 100.0,
            "typed past its width, the caret is at the right"
        );

        key(&mut tree, id, Key::Enter, false);
        relayout(&mut tree, root);
        assert_eq!(value.get_untracked(), "");
        assert_eq!(drawn_text_x(&mut tree, id), [("Search".to_owned(), 0.0)]);
        assert_eq!(drawn_rects(&mut tree, id)[0].x, 0.0, "the caret");
    }

    /// A text shortened from outside is shown from its start, not from where
    /// the longer one had scrolled to (#723).
    #[test]
    fn a_field_shortened_from_outside_shows_its_text_from_the_start() {
        let value = create_signal("a".repeat(80));
        let (mut tree, root, id) = field_in_container(text_input(value));
        caret_to_end(&mut tree, id);

        value.set("abc".to_owned());
        relayout(&mut tree, root);
        assert_eq!(drawn_text_x(&mut tree, id), [("abc".to_owned(), 0.0)]);
    }

    /// A row that overflows lays a clipped box out a second time, narrower,
    /// and the field in it with it, after the layout that read the field's
    /// text back. The scroll is fitted to the width it is drawn at, so the
    /// caret stays inside the field (#723).
    #[test]
    fn a_field_shortened_in_an_overflowing_row_keeps_its_caret_inside() {
        let value = create_signal("a".repeat(80));
        clear_pending_jobs();
        clear_scheduled_jobs();
        crate::reactive::focus::clear_focus();
        let mut tree = Tree::new();
        let root = tree.register(Box::new(
            crate::widgets::container()
                .layout(crate::layout::Flex::row())
                .child(
                    crate::widgets::container()
                        .overflow(crate::widgets::Overflow::Hidden)
                        .child(text_input(value)),
                )
                .child(crate::widgets::container().width(60.0).height(10.0)),
        ));
        tree.with_widget_mut(root, |w, id, t| w.register_children(t, id));
        let clip = tree.get_children(root)[0];
        let id = tree.get_children(clip)[0];
        relayout(&mut tree, root);
        request_focus(&tree, id);
        clear_pending_jobs();
        caret_to_end(&mut tree, id);

        value.set("a".repeat(40));
        relayout(&mut tree, root);
        let width = tree.get_bounds(id).unwrap().width;
        assert!(width < 200.0, "the row squeezed the field: {width}");
        let caret = drawn_rects(&mut tree, id)[0].x;
        assert!(
            (0.0..=width).contains(&caret),
            "the caret at {caret}, in a field {width} wide"
        );
    }

    /// A revealed password reads its text back on every layout. With its caret
    /// moved back from the end, a layout leaves its view where it was.
    #[test]
    fn a_revealed_password_with_its_caret_moved_back_keeps_its_view() {
        let password = crate::reactive::create_password();
        password.set(Secret::from("a".repeat(80)));
        let mask = create_signal('*');
        let (mut tree, root, id) =
            field_in_container(password_input(password).reveal(true).mask_char(mask));
        caret_to_end(&mut tree, id);
        for _ in 0..3 {
            key(&mut tree, id, Key::Left, false);
        }
        let before = drawn_rects(&mut tree, id)[0].x;

        // Something the field reads changes, so the field is laid out again.
        mask.set('.');
        relayout(&mut tree, root);
        assert_eq!(drawn_rects(&mut tree, id)[0].x, before);
    }

    /// Revealing is a value the field can be told, and the eye icon beside a
    /// password box is what needs it. Declaring it rather than rebuilding the
    /// field is what keeps the focus.
    ///
    /// Read off the caret's x, which sits at the end of the *displayed* text:
    /// bullets and `iiii` are different widths in any font.
    #[test]
    fn revealing_answers_to_a_signal() {
        let shown = create_signal(false);
        let password = crate::reactive::create_password();
        password.set(Secret::from("iiiiiiii".to_owned()));
        let (mut tree, root, id) = field_in_container(password_input(password).reveal(shown));

        caret_to_end(&mut tree, id);
        let masked = drawn_rects(&mut tree, id);
        assert_eq!(drawn_strings(&mut tree, id), ["••••••••"]);

        shown.set(true);
        relayout(&mut tree, root);
        assert_eq!(drawn_strings(&mut tree, id), ["iiiiiiii"]);
        assert_ne!(
            drawn_rects(&mut tree, id)[0].x,
            masked[0].x,
            "the caret did not follow the revealed text"
        );

        shown.set(false);
        relayout(&mut tree, root);
        assert_eq!(drawn_strings(&mut tree, id), ["••••••••"]);
        assert!(has_focus(id), "revealing cost the field its focus");
    }

    /// A revealed field follows a change to its text that keeps its length.
    #[test]
    fn a_revealed_field_follows_a_same_length_change() {
        let password = crate::reactive::create_password();
        password.set(Secret::from("abc".to_owned()));
        let (mut tree, root, id) = field_in_container(password_input(password).reveal(true));
        assert_eq!(drawn_strings(&mut tree, id), ["abc"]);

        password.set(Secret::from("xyz".to_owned()));
        relayout(&mut tree, root);
        assert_eq!(drawn_strings(&mut tree, id), ["xyz"]);
    }

    /// What the mask is made of is a value the field can be told.
    #[test]
    fn the_mask_character_answers_to_a_signal() {
        let mask = create_signal('.');
        let password = crate::reactive::create_password();
        password.set(Secret::from("aaaaaaaa".to_owned()));
        let (mut tree, root, id) = field_in_container(password_input(password).mask_char(mask));

        caret_to_end(&mut tree, id);
        let narrow = drawn_rects(&mut tree, id);

        mask.set('W');
        relayout(&mut tree, root);
        let wide = drawn_rects(&mut tree, id);

        assert!(
            wide[0].x > narrow[0].x,
            "eight W's have to be wider than eight full stops: {narrow:?} then \
             {wide:?}"
        );
    }

    /// Whether a caret is drawn at all, likewise.
    #[test]
    fn the_caret_answers_to_a_signal() {
        let show = create_signal(true);
        let (mut tree, root, id) =
            field_in_container(text_input(create_signal("hi".to_owned())).caret(show));

        assert_eq!(drawn_rects(&mut tree, id).len(), 1, "a caret to begin with");

        show.set(false);
        relayout(&mut tree, root);

        assert!(
            drawn_rects(&mut tree, id).is_empty(),
            "asked for no caret and got one anyway"
        );
        assert!(has_focus(id), "and the focus is still here");
    }

    /// A field's declared colour eases exactly as a text's does.
    ///
    /// The two widgets take their style setters from one list
    /// (`declares_text_style`), so this is parity being *observed* rather than
    /// assumed: the macro guarantees the method exists, and this guarantees the
    /// storage behind it is wired — an input that accepted a transition and
    /// ignored it would be the silently-dropped value the whole rule exists to
    /// prevent.
    #[test]
    fn a_declared_transition_eases_an_input_colour() {
        use crate::animation::Animate;

        let hue = create_signal(Color::rgb(0.0, 0.0, 0.0));
        let (mut tree, root, _id) = field_in_container(
            text_input(create_signal("abc".to_owned()))
                .color((move || hue.get()).transition(400.0)),
        );

        let t0 = std::time::Instant::now();
        drawn_text(&mut tree, root, t0);

        hue.set(Color::rgb(1.0, 1.0, 1.0));
        drawn_text(&mut tree, root, t0 + std::time::Duration::from_millis(1));
        let (midway, _) = drawn_text(&mut tree, root, t0 + std::time::Duration::from_millis(100))
            .expect("the field draws its text");

        assert!(
            midway.r > 0.01 && midway.r < 0.99,
            "an input's declared colour has to ease like a text's, got {midway:?}"
        );
    }

    /// The colour a field painted its furniture in, a quarter of the way into
    /// a 400 ms move from black to white that `declare` gave a motion to.
    ///
    /// Every frame is at a named instant, and the keys that place the caret
    /// are pressed at the first of them, which restarts the blink there. The
    /// caret is on screen for the whole run, so what `pick` reads is its
    /// colour and never whether it happened to be drawn.
    fn painted_partway(
        declare: impl FnOnce(TextInput, RwSignal<Color>) -> TextInput,
        value: &str,
        select_all: bool,
        pick: fn(rects: &[Color], texts: &[Color]) -> Option<Color>,
    ) -> Option<Color> {
        fn collect(
            node: &crate::renderer::RenderNode,
            rects: &mut Vec<Color>,
            texts: &mut Vec<Color>,
        ) {
            for cmd in &node.commands {
                match &**cmd {
                    crate::renderer::DrawCommand::RoundedRect { color, .. } => rects.push(*color),
                    crate::renderer::DrawCommand::Text { color, .. } => texts.push(*color),
                    _ => {}
                }
            }
            for child in &node.children {
                collect(child, rects, texts);
            }
        }
        let frame = |tree: &mut Tree, root: WidgetId, at: Instant| {
            let (mut rects, mut texts) = (Vec::new(), Vec::new());
            collect(&painted_at(tree, root, at), &mut rects, &mut texts);
            pick(&rects, &texts)
        };

        let hue = create_signal(Color::rgb(0.0, 0.0, 0.0));
        let (mut tree, root, id) =
            field_in_container(declare(text_input(create_signal(value.to_owned())), hue));

        let t0 = Instant::now();
        tree.set_event_instant(Some(t0));
        caret_to_end(&mut tree, id);
        if select_all {
            key(&mut tree, id, Key::Home, true);
        }
        tree.set_event_instant(None);
        frame(&mut tree, root, t0);

        hue.set(Color::rgb(1.0, 1.0, 1.0));
        frame(&mut tree, root, t0 + Duration::from_millis(1));
        frame(&mut tree, root, t0 + Duration::from_millis(100))
    }

    /// The caret, the band and the placeholder ease as the glyphs do: a
    /// palette that changes moves all four together, rather than three of them
    /// jumping while the text is on its way (#952).
    #[test]
    fn a_fields_furniture_eases_into_a_new_colour_as_its_text_does() {
        use crate::animation::Animate;

        let caret = painted_partway(
            |field, hue| field.cursor_color((move || hue.get()).transition(400.0)),
            "abc",
            false,
            // Focused with no selection, the caret is the one rectangle.
            |rects, _| rects.last().copied(),
        );
        let band = painted_partway(
            |field, hue| field.selection_color((move || hue.get()).transition(400.0)),
            "abc",
            true,
            // The band is drawn first, under the glyphs and the caret.
            |rects, _| rects.first().copied(),
        );
        let placeholder = painted_partway(
            |field, hue| {
                field
                    .placeholder("Search")
                    .placeholder_color((move || hue.get()).transition(400.0))
            },
            "",
            false,
            |_, texts| texts.first().copied(),
        );

        for (what, painted) in [
            ("caret", caret),
            ("selection band", band),
            ("placeholder", placeholder),
        ] {
            assert!(
                painted.is_some_and(|c| c.r > 0.01 && c.r < 0.99),
                "the {what} jumped rather than eased: painted {painted:?} a quarter of \
                 the way into its transition"
            );
        }
    }

    /// A field's own font size is resolved by its own `refresh`, so the door
    /// `Text` passes through has to be on this path too.
    ///
    /// One more way to see the same poisoning: a bad size reaches the glyph
    /// positions the caret is placed from as well as the measurement, so a field
    /// that has seen one keeps the size it had and stops following its signal.
    #[test]
    fn a_fields_font_size_follows_its_signal_again_once_the_signal_recovers() {
        use crate::animation::Animate;

        let ms = std::time::Duration::from_millis;
        let size = create_signal(10.0f32);
        let (mut tree, root, _id) = field_in_container(
            text_input(create_signal("abc".to_owned()))
                .font_size((move || size.get()).transition(200.0)),
        );

        let t0 = std::time::Instant::now();
        drawn_text(&mut tree, root, t0);

        size.set(f32::NAN);
        drawn_text(&mut tree, root, t0 + ms(1));
        drawn_text(&mut tree, root, t0 + ms(50));

        size.set(30.0);
        drawn_text(&mut tree, root, t0 + ms(100));

        let painted = drawn_text(&mut tree, root, t0 + ms(1000)).map(|(_, size)| size);
        assert!(
            painted.is_some_and(|size| (size - 30.0).abs() < 0.5),
            "a field given one bad size never followed its signal again: the \
             glyphs are drawn at {painted:?} rather than 30"
        );
    }

    /// A field resolves its colour on two complementary paths, and both are the
    /// door's.
    ///
    /// `refresh` reads it only where a motion was declared, and paint only where
    /// one was not, so no single scenario reaches both — this is the second.
    /// Nothing downstream guards: the channels go to the shader as they are.
    #[test]
    fn a_fields_colour_with_no_motion_is_painted_through_the_door() {
        use crate::animation::Animatable;

        let hue = create_signal(Color::rgba(f32::NAN, 0.0, 0.0, 1.0));
        let (mut tree, root, _id) =
            field_in_container(text_input(create_signal("abc".to_owned())).color(hue));

        let (painted, _) = drawn_text(&mut tree, root, std::time::Instant::now())
            .expect("the field draws its text");
        assert!(
            painted.channels().iter().all(|c| c.is_finite()),
            "a colour nobody can compute reached the shader: {painted:?}"
        );
    }

    /// And the path `refresh` owns: a colour with a motion, poisoned and then
    /// finite again.
    #[test]
    fn a_fields_colour_follows_its_signal_again_once_the_signal_recovers() {
        use crate::animation::Animate;

        let ms = std::time::Duration::from_millis;
        let hue = create_signal(Color::rgb(0.0, 0.0, 0.0));
        let (mut tree, root, _id) = field_in_container(
            text_input(create_signal("abc".to_owned()))
                .color((move || hue.get()).transition(200.0)),
        );

        let t0 = std::time::Instant::now();
        drawn_text(&mut tree, root, t0);

        hue.set(Color::rgba(f32::NAN, 0.0, 0.0, 1.0));
        drawn_text(&mut tree, root, t0 + ms(1));
        drawn_text(&mut tree, root, t0 + ms(50));

        // Red, not white: white is what a colour nobody declared falls back to.
        hue.set(Color::rgb(1.0, 0.0, 0.0));
        drawn_text(&mut tree, root, t0 + ms(100));

        let painted = drawn_text(&mut tree, root, t0 + ms(1000)).map(|(color, _)| color);
        assert!(
            painted.is_some_and(|color| color.r > 0.99 && color.g < 0.01),
            "a field given one bad colour never followed its signal again: \
             got {painted:?}"
        );
    }

    /// The field walks its own chain, so the fall-through is its own to get
    /// right — see `an_override_that_is_not_a_number_falls_through_to_the_declaration`
    /// for the rule and why a fold could not state it.
    #[test]
    fn an_override_that_is_not_a_number_falls_through_to_the_fields_declaration() {
        let hot = create_signal(true);
        let (mut tree, root, _id) = field_in_container(
            text_input(create_signal("abc".to_owned()))
                .font_size(32.0)
                .color(Color::RED)
                .state(hot, |s: TextStyle| {
                    s.font_size(f32::NAN)
                        .color(Color::rgba(f32::NAN, 0.0, 0.0, 1.0))
                }),
        );

        let (color, size) = drawn_text(&mut tree, root, std::time::Instant::now())
            .expect("the field draws its text");
        assert!(
            (size - 32.0).abs() < 0.01,
            "a bad override falls through to the size the field declares, not to \
             the default: got {size}"
        );
        assert_eq!(color, Color::RED, "and to the colour it declares");
    }

    /// A field's font size appears after a measure too, under a box of exact
    /// size that hands it the same constraints in both passes.
    ///
    /// The field is never skipped itself; the box around it is, and nothing
    /// that box declares moves. What keeps it laid out for real is the size the
    /// measure placed in the field without letting it appear.
    /// Read off the glyphs rather than the box: the field's height only grows.
    #[test]
    fn a_font_size_under_an_exact_box_appears_after_a_measure() {
        use crate::prelude::*;

        let mut tree = Tree::new();
        let root = tree.register(Box::new(
            container().width(200.0).height(100.0).child(
                container().width(200.0).height(60.0).child(
                    text_input(create_signal(String::from("entering"))).font_size(
                        40.0f32
                            .transition(Transition::new(100.0, TimingFunction::Linear))
                            .entering_from(10.0),
                    ),
                ),
            ),
        ));
        tree.with_widget_mut(root, |w, id, t| w.register_children(t, id));
        let field = tree.get_children(tree.get_children(root)[0])[0];

        let t0 = std::time::Instant::now();
        // The loop's order: jobs, the layout roots they queued — the inner box
        // is one — at the constraints they last had, then the surface root.
        let frame = |tree: &mut Tree, ms: u64, constraints: Constraints| {
            tree.set_frame_instant(Some(t0 + std::time::Duration::from_millis(ms)));
            let roots = [root].into_iter().collect();
            crate::jobs::distribute_jobs(tree, &roots);
            let drained = crate::jobs::drain_surface_jobs(root);
            let mut layout_roots = Vec::new();
            crate::jobs::process_jobs(&drained, tree, &mut layout_roots);
            crate::jobs::recycle_job_buffer(drained);
            tree.lay_out_from_boundaries(layout_roots);
            tree.layout_widget(root, constraints);
            let node = paint_once(tree, field);
            tree.set_frame_instant(None);
            node.commands.iter().find_map(|cmd| match &**cmd {
                crate::renderer::DrawCommand::Text { font_size, .. } => Some(*font_size),
                _ => None,
            })
        };
        // The popup path first: a measure of the natural size, before the
        // layouts that place it.
        let measure = |tree: &mut Tree, ms: u64, constraints: Constraints| {
            tree.set_frame_instant(Some(t0 + std::time::Duration::from_millis(ms)));
            let _ = crate::jobs::pump_and_measure(tree, root, constraints);
            tree.set_frame_instant(None);
        };
        measure(&mut tree, 0, Constraints::new(200.0, 0.0, 200.0, 300.0));
        let loose = Constraints::new(0.0, 0.0, 200.0, 100.0);
        frame(&mut tree, 0, loose);
        let midway = frame(&mut tree, 50, loose).expect("the field draws its text");
        assert!(
            midway > 10.0 && midway < 40.0,
            "the size has to grow rather than be grown, got {midway}"
        );
    }

    /// A laid-out input, focused unless told otherwise.
    fn field(input: TextInput, focused: bool) -> (Tree, WidgetId) {
        clear_pending_jobs();
        clear_scheduled_jobs();
        crate::reactive::focus::clear_focus();

        let mut tree = Tree::new();
        let id = tree.register(Box::new(input));
        tree.with_widget_mut(id, |w, id, t| w.register_children(t, id));
        tree.layout_widget(id, Constraints::new(0.0, 0.0, 200.0, 40.0));
        if focused {
            request_focus(&tree, id);
        }
        clear_pending_jobs();
        (tree, id)
    }

    fn advance(tree: &mut Tree, id: WidgetId) -> bool {
        tree.with_widget_mut(id, |w, id, t| w.advance_animations(t, id))
            .unwrap_or(false)
    }

    fn paint_once(tree: &mut Tree, id: WidgetId) -> crate::renderer::RenderNode {
        let mut node = crate::renderer::RenderNode::new(id.as_u64());
        tree.paint_widget(id, &mut node, 1.0);
        node
    }

    #[test]
    fn painting_a_focused_caret_asks_for_the_wake_that_toggles_it() {
        // The regression: the toggle lives in `advance_animations`, which the loop
        // only calls for an Animation job, and *nothing* asked for one — focus from
        // a click, from `autofocus` or from `WidgetRef::focus()` all queue a plain
        // repaint. So the caret never blinked at all, while the tests that called
        // `advance_animations` by hand were happy: they skipped the broken part.
        let (mut tree, id) = field(text_input(create_signal(String::new())), true);
        assert_eq!(next_deadline(), None, "nothing has been drawn yet");

        paint_once(&mut tree, id);

        assert!(
            next_deadline().is_some(),
            "a caret on screen has to ask to be woken, or it stays as it is forever"
        );
    }

    #[test]
    fn the_blink_keeps_asking_after_each_toggle() {
        // One wake is a blink that stops after half a cycle.
        let (mut tree, id) = field(text_input(create_signal(String::new())), true);
        paint_once(&mut tree, id);

        advance(&mut tree, id);
        clear_pending_jobs();
        clear_scheduled_jobs();
        paint_once(&mut tree, id);

        assert!(next_deadline().is_some());
    }

    #[test]
    fn painting_a_field_without_a_caret_asks_for_nothing() {
        let (mut tree, id) = field(text_input(create_signal(String::new())).no_caret(), true);

        paint_once(&mut tree, id);

        assert_eq!(
            next_deadline(),
            None,
            "no caret, no wake — this is what a lock screen costs while nobody \
             touches it"
        );
    }

    #[test]
    fn painting_an_unfocused_field_asks_for_nothing() {
        let (mut tree, id) = field(text_input(create_signal(String::new())), false);

        paint_once(&mut tree, id);

        assert_eq!(next_deadline(), None);
    }

    #[test]
    fn advancing_a_blinking_caret_never_asks_for_a_frame() {
        // The division of labour: `advance_animations` applies the toggle, `paint`
        // asks for the next wake. What neither may do is ask for an animation
        // frame, which means "advance me every frame" and is what pinned the loop
        // at 60 fps to redraw the same pixels 113 frames out of 114 — and
        // answering `true` is asking for one, because the loop honours it.
        let (mut tree, id) = field(text_input(create_signal(String::new())), true);

        let wants_a_frame = advance(&mut tree, id);

        assert!(
            !wants_a_frame,
            "a blink is due on a deadline, and `true` would be a frame every vsync"
        );
        assert!(
            !queued_job_types(id).contains(&JobType::Animation),
            "queued: {:?}",
            queued_job_types(id)
        );
    }

    #[test]
    fn a_field_without_a_caret_asks_for_nothing() {
        let (mut tree, id) = field(text_input(create_signal(String::new())).no_caret(), true);

        let wants_a_frame = advance(&mut tree, id);

        assert!(!wants_a_frame);
        assert_eq!(
            next_deadline(),
            None,
            "no caret, no blink, nothing to wake the loop for — this is what a \
             lock screen costs while nobody touches it"
        );
    }

    #[test]
    fn an_unfocused_field_asks_for_nothing() {
        let (mut tree, id) = field(text_input(create_signal(String::new())), false);

        let wants_a_frame = advance(&mut tree, id);

        assert!(!wants_a_frame);
        assert_eq!(next_deadline(), None);
    }

    #[test]
    fn a_focused_field_whose_surface_is_without_the_keyboard_asks_for_nothing() {
        // The field keeps the focus while the keyboard is elsewhere (#726),
        // and a bar's field kept that way all night must not wake the loop
        // twice a second for a caret nobody can type at.
        let (mut tree, id) = field(text_input(create_signal(String::new())), true);
        tree.set_event_instant(Some(std::time::Instant::now()));
        tree.dispatch(id, &Event::FocusOut);
        tree.set_event_instant(None);
        clear_pending_jobs();

        let wants_a_frame = advance(&mut tree, id);
        paint_once(&mut tree, id);

        assert!(has_focus(id), "the focus stayed");
        assert!(!wants_a_frame, "but the caret asks for no frame");
        assert_eq!(next_deadline(), None, "and for no wake");
    }

    /// The caret stands between the figures a feature drew, and the field is
    /// as tall as the face its style picked — each followed through a write.
    mod font_style_and_features {
        use super::*;
        use crate::widgets::{FontFamily, FontFeatures, FontStyle};

        const REGULAR: &[u8] = include_bytes!("../../tests/assets/GuidoFigures-Regular.ttf");
        const ITALIC: &[u8] = include_bytes!("../../tests/assets/GuidoFigures-Italic.ttf");

        /// `make_figures_fixture.py`: a "1" of 440 units and a "0" of 400 on
        /// a 1000 em, both 600 under `tnum`; an upright line of 1.0 of the
        /// size and an italic one of 1.2.
        fn figures() -> FontFamily {
            crate::load_font(REGULAR.to_vec());
            crate::load_font(ITALIC.to_vec());
            FontFamily::name("Guido Figures")
        }

        fn assert_near(actual: f32, expected: f32, what: &str) {
            assert!(
                (actual - expected).abs() < 0.01,
                "{what}: got {actual}, expected {expected}"
            );
        }

        #[test]
        fn the_caret_follows_the_figures_its_features_draw() {
            let family = figures();
            let features = create_signal(FontFeatures::new());
            let (mut tree, root, id) = field_in_container(
                text_input(create_signal("10".to_owned()))
                    .font_family(family)
                    .font_size(20.0)
                    .font_features(features),
            );
            caret_to_end(&mut tree, id);
            let rects = drawn_rects(&mut tree, id);
            assert_near(rects[0].x, 16.8, "after proportional figures");

            features.set(FontFeatures::new().enable(b"tnum"));
            relayout(&mut tree, root);
            let rects = drawn_rects(&mut tree, id);
            assert_near(rects[0].x, 24.0, "after tabular ones");
        }

        #[test]
        fn a_field_is_as_tall_as_the_face_its_style_picks() {
            let family = figures();
            let style = create_signal(FontStyle::Normal);
            let (mut tree, root, id) = field_in_container(
                text_input(create_signal("10".to_owned()))
                    .font_family(family)
                    .font_size(20.0)
                    .font_style(style),
            );
            let upright = tree.cached_size(id).expect("laid out").height;
            style.set(FontStyle::Italic);
            relayout(&mut tree, root);
            let italic = tree.cached_size(id).expect("laid out").height;
            assert_near(italic - upright, 4.0, "the italic face's taller line");
        }
    }

    /// What a field measures its caret, its selection and its clicks against
    /// once it is spaced — with the vendored font, so a glyph's advance is
    /// DejaVu Sans Mono's 1233 of 2048 units and every boundary is a number
    /// worked out by hand.
    mod letter_spacing {
        use super::*;
        use crate::widgets::FontFamily;

        const FONT: &[u8] = include_bytes!("../../tests/assets/DejaVuSansMono.ttf");
        /// One glyph's advance at the default 14 px.
        const ADVANCE: f32 = 1233.0 / 2048.0 * 14.0;

        fn dejavu() -> FontFamily {
            // The measurer reads the registered fonts when this thread first
            // builds it, so they are registered before anything is measured.
            crate::load_font(FONT.to_vec());
            FontFamily::name("DejaVu Sans Mono")
        }

        /// The x of the one rect a focused field with no selection draws.
        fn caret_x(tree: &mut Tree, id: WidgetId) -> f32 {
            let rects = drawn_rects(tree, id);
            assert_eq!(rects.len(), 1, "the caret, and nothing else: {rects:?}");
            rects[0].x
        }

        fn assert_near(actual: f32, expected: f32, what: &str) {
            assert!(
                (actual - expected).abs() < 0.01,
                "{what}: got {actual}, expected {expected}"
            );
        }

        #[test]
        fn the_caret_stands_after_the_spacing_of_every_letter_before_it() {
            let family = dejavu();
            let (mut tree, _, id) = field_in_container(
                text_input(create_signal("abcd".to_owned()))
                    .font_family(family)
                    .letter_spacing(3.0),
            );
            caret_to_end(&mut tree, id);
            assert_near(caret_x(&mut tree, id), 4.0 * (ADVANCE + 3.0), "at the end");

            key(&mut tree, id, Key::Left, false);
            assert_near(caret_x(&mut tree, id), 3.0 * (ADVANCE + 3.0), "one back");
        }

        /// A letter and a mark the font cannot compose are two glyphs of one
        /// cluster, each taking a spacing: the caret before the cluster
        /// stands before the letter, not after it.
        #[test]
        fn the_caret_before_a_marked_letter_stands_before_it() {
            let family = dejavu();
            let (mut tree, _, id) = field_in_container(
                text_input(create_signal("x\u{301}".to_owned()))
                    .font_family(family)
                    .letter_spacing(3.0),
            );
            caret_to_end(&mut tree, id);
            assert_near(caret_x(&mut tree, id), ADVANCE + 6.0, "at the end");

            key(&mut tree, id, Key::Home, false);
            assert_near(caret_x(&mut tree, id), 0.0, "at the start");
        }

        #[test]
        fn a_selection_spans_the_spaced_letters() {
            let family = dejavu();
            let (mut tree, _, id) = field_in_container(
                text_input(create_signal("abcd".to_owned()))
                    .font_family(family)
                    .letter_spacing(3.0),
            );
            caret_to_end(&mut tree, id);
            key(&mut tree, id, Key::Left, true);
            key(&mut tree, id, Key::Left, true);
            let band = drawn_rects(&mut tree, id)[0];
            assert_near(
                band.x,
                2.0 * (ADVANCE + 3.0),
                "the band starts at boundary 2",
            );
            assert_near(
                band.width,
                2.0 * (ADVANCE + 3.0),
                "and is two spaced letters wide",
            );
        }

        /// A click lands on the nearest boundary of the spaced line: two
        /// spaced letters in is boundary 2, where the unspaced one would put
        /// it past the third letter.
        #[test]
        fn a_click_lands_on_the_boundary_of_the_spaced_line() {
            let family = dejavu();
            let (mut tree, _, id) = field_in_container(
                text_input(create_signal("abcdefgh".to_owned()))
                    .font_family(family)
                    .letter_spacing(6.0),
            );
            let x = 2.0 * (ADVANCE + 6.0) + 1.0;
            for event in [
                Event::mouse_down(x, 8.0, crate::widgets::MouseButton::Left),
                Event::mouse_up(x, 8.0, crate::widgets::MouseButton::Left),
            ] {
                tree.with_widget_mut(id, |w, wid, t| w.event(t, wid, &event));
            }
            assert_near(caret_x(&mut tree, id), 2.0 * (ADVANCE + 6.0), "the caret");
        }

        /// The spacing is a declared value, so a write re-measures the
        /// positions the caret is placed from.
        #[test]
        fn a_fields_spacing_follows_its_signal() {
            let family = dejavu();
            let spacing = create_signal(0.0f32);
            let (mut tree, root, id) = field_in_container(
                text_input(create_signal("abcd".to_owned()))
                    .font_family(family)
                    .letter_spacing(spacing),
            );
            caret_to_end(&mut tree, id);
            assert_near(caret_x(&mut tree, id), 4.0 * ADVANCE, "unspaced");

            spacing.set(2.0);
            relayout(&mut tree, root);
            assert_near(caret_x(&mut tree, id), 4.0 * (ADVANCE + 2.0), "spaced");
        }

        /// A password field spaces the characters it draws, which are its
        /// mask's: the caret follows them and every drawn text carries it.
        #[test]
        fn a_password_spaces_its_mask() {
            let family = dejavu();
            let password = crate::reactive::create_password();
            password.set(Secret::from("abcd".to_owned()));
            let (mut tree, _, id) = field_in_container(
                password_input(password)
                    .font_family(family)
                    .letter_spacing(3.0),
            );
            caret_to_end(&mut tree, id);
            assert_near(caret_x(&mut tree, id), 4.0 * (ADVANCE + 3.0), "the caret");

            fn spacings(node: &crate::renderer::RenderNode, out: &mut Vec<(String, f32)>) {
                for cmd in &node.commands {
                    if let crate::renderer::DrawCommand::Text {
                        text,
                        letter_spacing,
                        ..
                    } = &**cmd
                    {
                        out.push((text.to_string(), *letter_spacing));
                    }
                }
                node.children.iter().for_each(|c| spacings(c, out));
            }
            let mut drawn = Vec::new();
            spacings(&paint_once(&mut tree, id), &mut drawn);
            assert_eq!(drawn, [("••••".to_owned(), 3.0)]);
        }
    }
}
