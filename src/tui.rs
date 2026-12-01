use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use ratatui::{DefaultTerminal, Frame};

use crate::diff::{Row, RowKind};
use crate::editor::editor_command;
use crate::moves::{Direction, Moves, detect};
use crate::palette::Palette;
use crate::project::LayerMode;
use crate::render::{empty_message, file_title};
use crate::review::{ChangeStatus, Detection, FileReview, Layers, Summary};
use crate::store::{End, Note, NoteSide, NoteStore, ReviewStore};

/// Key help, most-used first: a narrow terminal cuts the end off. `?` shows them all.
const HELP: &str = " ↑↓ move  ←→ pane  ]/[ change  }/{ file  / search  r reviewed  m note  c t i l f w layers  a all  ? help  q quit";

/// A titled group of (keys, action) pairs on the `?` screen.
type KeyGroup = (&'static str, &'static [(&'static str, &'static str)]);

/// Every key, for the `?` screen, as two columns of groups.
const KEYS: [&[KeyGroup]; 2] = [
    &[
        (
            "Move",
            &[
                ("↑ ↓  j k", "move: files, or the diff cursor"),
                ("← →  Tab ⏎", "switch pane"),
                ("z", "hide / show the file list"),
                ("] [", "next / previous change (on across files)"),
                ("} {", "next / previous file"),
                ("Space  b", "page down / up"),
                ("d  u", "half a page down / up"),
                ("g  G", "top / bottom (in files: first / last)"),
                ("/  n  N", "search; next / previous match"),
            ],
        ),
        (
            "Other",
            &[
                ("Esc", "back: leave the diff, cancel, clear search"),
                ("?", "this help"),
                ("q", "quit"),
            ],
        ),
    ],
    &[
        (
            "Review",
            &[
                ("r", "mark reviewed, go to the next file"),
                ("m", "note the line under the cursor"),
                ("V", "select lines for one note: j/k extend, m note"),
                ("P", "note on the change as a whole"),
                ("Alt+⏎", "new line, while writing a note"),
                ("E", "copy all notes as one prompt"),
                ("o", "open in $EDITOR at the line"),
            ],
        ),
        (
            "Layers: key hides / shows, Shift = only",
            &[
                ("c  C", "comments"),
                ("t  T", "tests"),
                ("i  I", "imports"),
                ("l  L", "logging"),
                ("f  F", "formatting-only changes"),
                ("w  W", "Markdown files"),
                ("a", "all filters off / back on"),
                ("M", "collapse moved blocks"),
                ("s", "syntax colouring on / off"),
            ],
        ),
    ],
];

/// The pane the arrow keys act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Files,
    Diff,
}

/// Text being typed: a note (on the cursor's line, or `General`ly on the change as a
/// whole), or a search in the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Note(String),
    General(String),
    Search(String),
}

/// The layers, as keys for remembering what a layer was before *only*.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Layer {
    Comments,
    Tests,
    Imports,
    Logging,
    Formatting,
    Markdown,
}

/// The line of a file a diff line stands for, so notes can be attached to it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Anchor {
    side: NoteSide,
    line: usize,
    code: String,
}

/// The diff pane's content for one file.
struct DiffView {
    lines: Vec<Line<'static>>,
    /// For each line, the file line it stands for.
    anchors: Vec<Option<Anchor>>,
    /// For each line that shows code, that code, for search.
    texts: Vec<Option<String>>,
    /// For each line, the hunk it is in; `None` for headers and blank lines.
    hunk_of: Vec<Option<usize>>,
    /// The first changed line of each hunk.
    changes: Vec<usize>,
}

/// Where the cursor is in file terms, so it can be found again after the view changes.
#[derive(Debug, Clone, Copy)]
struct Place {
    side: NoteSide,
    line: usize,
    /// The cursor's row on screen, kept so the view does not jump.
    row: usize,
}

/// Copies text to the system clipboard; returns whether it worked.
pub type Clipboard = fn(&str) -> bool;

pub struct App {
    pub files: Vec<FileReview>,
    pub layers: Layers,
    /// Indices into `files` of the files the file layers (tests, Markdown) currently list.
    visible: Vec<usize>,
    /// Position in the visible list.
    pub selected: usize,
    /// Line of the diff pane the cursor is on.
    pub cursor: usize,
    pub scroll: usize,
    pub focus: Focus,
    pub store: ReviewStore,
    pub notes: NoteStore,
    /// The prompt being typed, if one is open.
    pub input: Option<Input>,
    /// Where typing goes in the input, in characters from its start.
    input_cursor: usize,
    /// The range the open note editor writes to: both ends the same for a line note.
    editing: Option<(End, End)>,
    /// Where the block being selected with `V` started: the file's index in `files`,
    /// and the line. It only counts while that file is the selected one.
    selection: Option<(usize, End)>,
    /// The last search, highlighted in the diff until cleared with Esc.
    pub search: Option<String>,
    pub show_help: bool,
    /// The file list is drawn; `z` hides it to give the diff the whole width.
    pub show_files: bool,
    /// A one-off message for the status bar, cleared by the next key.
    pub message: Option<String>,
    pub clipboard: Clipboard,
    /// Moved blocks among the listed files, keyed by (visible position, hunk, row).
    moves: Moves,
    /// Show each moved block as its one-line marker only.
    pub collapse_moves: bool,
    /// What each layer was before it was switched to *only*, to switch back to.
    before_only: HashMap<Layer, LayerMode>,
    /// The layers as they were when `a` showed everything, for `a` to bring back.
    saved_layers: Option<Layers>,
    /// The working tree's top-level directory; changed paths are relative to it.
    pub root: PathBuf,
    /// A file and line to open in the editor, for the run loop to carry out.
    pub open_request: Option<(PathBuf, usize)>,
    /// What is being reviewed, shown on the right of the diff's top line:
    /// "origin/main...feature", "PR 7".
    pub title: String,
    pub palette: Palette,
    /// Colour code by syntax; off leaves only the diff's own colouring.
    pub syntax: bool,
    pub quit: bool,
    /// Height of the diff pane at the last draw, for paging and keeping the cursor visible.
    diff_height: usize,
    /// Width of the diff pane's text at the last draw, for wrapping notes.
    diff_width: usize,
}

impl App {
    pub fn new(files: Vec<FileReview>, layers: Layers) -> App {
        App::with_stores(
            files,
            layers,
            ReviewStore::in_memory(),
            NoteStore::in_memory(),
        )
    }

    pub fn with_stores(
        files: Vec<FileReview>,
        layers: Layers,
        store: ReviewStore,
        notes: NoteStore,
    ) -> App {
        let mut app = App {
            files,
            layers,
            visible: Vec::new(),
            selected: 0,
            cursor: 0,
            scroll: 0,
            focus: Focus::Files,
            store,
            notes,
            input: None,
            input_cursor: 0,
            editing: None,
            selection: None,
            search: None,
            show_help: false,
            show_files: true,
            message: None,
            clipboard: system_clipboard,
            moves: Moves::new(),
            collapse_moves: false,
            before_only: HashMap::new(),
            saved_layers: None,
            root: PathBuf::from("."),
            open_request: None,
            title: String::new(),
            palette: Palette::TRUE_COLOR,
            syntax: true,
            quit: false,
            diff_height: 20,
            diff_width: 80,
        };
        app.refilter();
        app.refresh_moves();
        app.go_to_first_change();
        app
    }

    /// The file under the cursor, if any file is listed.
    pub fn current(&self) -> Option<&FileReview> {
        self.visible
            .get(self.selected)
            .map(|&index| &self.files[index])
    }

    /// Rebuilds the visible list after a layer changed, keeping the selection on the
    /// same file when it is still listed.
    fn refilter(&mut self) {
        let current = self.visible.get(self.selected).copied();
        self.visible = (0..self.files.len())
            .filter(|&index| self.files[index].is_visible(self.layers))
            .collect();
        match current.and_then(|index| self.visible.iter().position(|&i| i == index)) {
            Some(position) => self.selected = position,
            None => {
                self.selected = self.selected.min(self.visible.len().saturating_sub(1));
                self.go_to_first_change();
            }
        }
    }

    /// Puts the cursor on the current file's first change.
    fn go_to_first_change(&mut self) {
        self.cursor = self.diff_view().changes.first().copied().unwrap_or(0);
        self.scroll = self.cursor.saturating_sub(1);
    }

    /// Re-finds moved blocks: what counts as moved depends on the layers and the files listed.
    fn refresh_moves(&mut self) {
        let listed: Vec<&FileReview> = self.visible.iter().map(|&i| &self.files[i]).collect();
        self.moves = detect(&listed, self.layers.into());
    }

    /// Number of moved blocks among the listed files.
    pub fn moved_blocks(&self) -> usize {
        self.moves
            .values()
            .filter(|moved| moved.starts_block && moved.direction == Direction::To)
            .count()
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.show_help {
            self.show_help = false;
            return;
        }
        if self.input.is_some() {
            self.handle_input_key(key);
            if self.input.is_none() {
                self.settle_selection();
            }
            return;
        }
        self.message = None;
        if self.selection.is_some() {
            self.handle_selecting_key(key);
            return;
        }
        self.act(key);
    }

    /// What a key does outside the input prompts.
    fn act(&mut self, key: KeyEvent) {
        let half_page = (self.diff_height / 2).max(1);
        let page = self.diff_height.saturating_sub(1).max(1);
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Esc => match self.focus {
                Focus::Diff => self.focus_files(),
                Focus::Files => self.search = None,
            },

            KeyCode::Right | KeyCode::Enter => self.focus = Focus::Diff,
            KeyCode::Left => self.focus_files(),
            KeyCode::Tab | KeyCode::BackTab => match self.focus {
                Focus::Files => self.focus = Focus::Diff,
                Focus::Diff => self.focus_files(),
            },
            KeyCode::Char('z') => self.toggle_files(),
            KeyCode::Down | KeyCode::Char('j') => match self.focus {
                Focus::Files => self.select(self.selected.saturating_add(1)),
                Focus::Diff => self.move_cursor(self.cursor.saturating_add(1)),
            },
            KeyCode::Up | KeyCode::Char('k') => match self.focus {
                Focus::Files => self.select(self.selected.saturating_sub(1)),
                Focus::Diff => self.move_cursor(self.cursor.saturating_sub(1)),
            },
            KeyCode::Char(']') => self.next_change(),
            KeyCode::Char('[') => self.previous_change(),
            KeyCode::Char('}') => self.select(self.selected.saturating_add(1)),
            KeyCode::Char('{') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Char(' ') | KeyCode::PageDown => self.page(page as isize),
            KeyCode::Char('b') | KeyCode::PageUp => self.page(-(page as isize)),
            KeyCode::Char('d') => self.page(half_page as isize),
            KeyCode::Char('u') => self.page(-(half_page as isize)),
            KeyCode::Char('g') | KeyCode::Home => match self.focus {
                Focus::Files => self.select(0),
                Focus::Diff => self.move_cursor(0),
            },
            KeyCode::Char('G') | KeyCode::End => match self.focus {
                Focus::Files => self.select(usize::MAX),
                Focus::Diff => self.move_cursor(usize::MAX),
            },
            KeyCode::Char('/') => self.start_input(Input::Search(String::new())),
            KeyCode::Char('n') => self.find(true),
            KeyCode::Char('N') => self.find(false),

            KeyCode::Char('r') => self.toggle_reviewed(),
            KeyCode::Char('m') => self.open_note(),
            KeyCode::Char('V') => self.start_selection(),
            KeyCode::Char('P') => self.open_general_note(),
            KeyCode::Char('E') => self.export_notes(),
            KeyCode::Char('o') => self.request_open(),

            KeyCode::Char('c') => self.toggle_hidden(Layer::Comments),
            KeyCode::Char('C') => self.toggle_only(Layer::Comments),
            KeyCode::Char('t') => self.toggle_hidden(Layer::Tests),
            KeyCode::Char('T') => self.toggle_only(Layer::Tests),
            KeyCode::Char('i') => self.toggle_hidden(Layer::Imports),
            KeyCode::Char('I') => self.toggle_only(Layer::Imports),
            KeyCode::Char('l') => self.toggle_hidden(Layer::Logging),
            KeyCode::Char('L') => self.toggle_only(Layer::Logging),
            KeyCode::Char('f') => self.toggle_hidden(Layer::Formatting),
            KeyCode::Char('F') => self.toggle_only(Layer::Formatting),
            KeyCode::Char('w') => self.toggle_hidden(Layer::Markdown),
            KeyCode::Char('W') => self.toggle_only(Layer::Markdown),
            KeyCode::Char('s') => self.syntax = !self.syntax,
            KeyCode::Char('a') => self.toggle_all(),
            KeyCode::Char('M') => {
                let place = self.place();
                self.collapse_moves = !self.collapse_moves;
                self.restore(place);
            }
            _ => {}
        }
    }

    fn handle_input_key(&mut self, key: KeyEvent) {
        let Some(input) = self.input.as_mut() else {
            return;
        };
        let is_note = !matches!(input, Input::Search(_));
        let text = match input {
            Input::Note(text) | Input::General(text) | Input::Search(text) => text,
        };
        let chars = text.chars().count();
        self.input_cursor = self.input_cursor.min(chars);
        let at = |cursor: usize| {
            text.char_indices()
                .nth(cursor)
                .map_or(text.len(), |(i, _)| i)
        };
        match key.code {
            KeyCode::Esc => {
                self.input = None;
                self.editing = None;
            }
            // Terminals send Enter for Shift+Enter; Alt+Enter is the one that comes through.
            KeyCode::Enter
                if is_note
                    && key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                text.insert(at(self.input_cursor), '\n');
                self.input_cursor += 1;
            }
            KeyCode::Enter => match self.input.take() {
                Some(Input::Note(text)) => self.save_note(text),
                Some(Input::General(text)) => self.save_general_note(text),
                Some(Input::Search(query)) => {
                    if !query.is_empty() {
                        self.search = Some(query);
                    }
                    self.find(true);
                }
                None => {}
            },
            KeyCode::Left => self.input_cursor = self.input_cursor.saturating_sub(1),
            KeyCode::Right => self.input_cursor = (self.input_cursor + 1).min(chars),
            KeyCode::Home => self.input_cursor = 0,
            KeyCode::End => self.input_cursor = chars,
            KeyCode::Backspace if self.input_cursor > 0 => {
                self.input_cursor -= 1;
                text.remove(at(self.input_cursor));
            }
            KeyCode::Delete if self.input_cursor < chars => {
                text.remove(at(self.input_cursor));
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                text.insert(at(self.input_cursor), c);
                self.input_cursor += 1;
            }
            _ => {}
        }
    }

    /// Opens `input` with the cursor at the end of its text.
    fn start_input(&mut self, input: Input) {
        self.input_cursor = match &input {
            Input::Note(text) | Input::General(text) | Input::Search(text) => text.chars().count(),
        };
        self.input = Some(input);
    }

    fn layer_mut(&mut self, layer: Layer) -> &mut LayerMode {
        match layer {
            Layer::Comments => &mut self.layers.comments,
            Layer::Tests => &mut self.layers.tests,
            Layer::Imports => &mut self.layers.imports,
            Layer::Logging => &mut self.layers.logging,
            Layer::Formatting => &mut self.layers.formatting,
            Layer::Markdown => &mut self.layers.markdown,
        }
    }

    /// Lower-case layer key: hidden ↔ shown; from *only*, back to shown.
    fn toggle_hidden(&mut self, layer: Layer) {
        let before = self.where_am_i();
        let mode = self.layer_mut(layer);
        *mode = match *mode {
            LayerMode::Shown => LayerMode::Hidden,
            LayerMode::Hidden | LayerMode::Only => LayerMode::Shown,
        };
        self.layers_changed(before);
    }

    /// Shifted layer key: the layer alone; pressed again, back to what it was.
    fn toggle_only(&mut self, layer: Layer) {
        let before = self.where_am_i();
        let current = *self.layer_mut(layer);
        let next = if current == LayerMode::Only {
            self.before_only.remove(&layer).unwrap_or(LayerMode::Shown)
        } else {
            self.before_only.insert(layer, current);
            LayerMode::Only
        };
        *self.layer_mut(layer) = next;
        self.layers_changed(before);
    }

    /// `a`: with any layer filtering, shows everything and remembers how it was; pressed
    /// again, puts it back. With nothing to put back, hides every layer.
    fn toggle_all(&mut self) {
        let before = self.where_am_i();
        let all = |mode| Layers {
            comments: mode,
            tests: mode,
            imports: mode,
            logging: mode,
            formatting: mode,
            markdown: mode,
        };
        let (next, message) = if self.layers != all(LayerMode::Shown) {
            self.saved_layers = Some(self.layers);
            (
                all(LayerMode::Shown),
                "all layers shown · a puts the filters back",
            )
        } else {
            match self.saved_layers.take() {
                Some(saved) => (saved, "filters back on"),
                None => (all(LayerMode::Hidden), "every layer hidden"),
            }
        };
        self.layers = next;
        self.before_only.clear();
        self.layers_changed(before);
        self.message = Some(message.to_string());
    }

    /// The selected file and the cursor's place in it, taken before a layer changes.
    fn where_am_i(&self) -> (Option<usize>, Option<Place>) {
        (self.visible.get(self.selected).copied(), self.place())
    }

    /// Re-derives everything a layer change affects, keeping the cursor on the same line
    /// of the same file where that line is still shown.
    fn layers_changed(&mut self, (file, place): (Option<usize>, Option<Place>)) {
        self.refilter();
        self.refresh_moves();
        if self.visible.get(self.selected).copied() == file {
            self.restore(place);
        }
    }

    /// The cursor's position in file terms: its own line, or the nearest line above it.
    fn place(&self) -> Option<Place> {
        let view = self.diff_view();
        let at = self.cursor.min(view.anchors.len().saturating_sub(1));
        let anchor = (0..=at)
            .rev()
            .chain(at + 1..view.anchors.len())
            .find_map(|i| view.anchors.get(i)?.as_ref())?;
        Some(Place {
            side: anchor.side,
            line: anchor.line,
            row: self.cursor.saturating_sub(self.scroll),
        })
    }

    /// Puts the cursor back on `place` — the same line if still shown, otherwise the
    /// closest one — at the same height on screen.
    fn restore(&mut self, place: Option<Place>) {
        let Some(place) = place else {
            self.go_to_first_change();
            return;
        };
        let view = self.diff_view();
        let closest = view
            .anchors
            .iter()
            .enumerate()
            .filter_map(|(i, anchor)| Some((i, anchor.as_ref()?)))
            .min_by_key(|(_, anchor)| {
                let other_side = usize::from(anchor.side != place.side);
                (anchor.line.abs_diff(place.line), other_side)
            });
        match closest {
            Some((index, _)) => {
                self.cursor = index;
                self.scroll = index.saturating_sub(place.row);
            }
            None => self.go_to_first_change(),
        }
    }

    /// Moves the cursor to the next change, on into the next file that has one.
    fn next_change(&mut self) {
        if let Some(&line) = self
            .diff_view()
            .changes
            .iter()
            .find(|&&line| line > self.cursor)
        {
            self.jump_to(line);
            return;
        }
        let next = (self.selected + 1..self.visible.len())
            .find(|&position| !self.diff_view_of(position).changes.is_empty());
        match next {
            Some(position) => self.select(position),
            None => self.message = Some("no more changes".to_string()),
        }
    }

    /// Moves the cursor to the previous change, back into the previous file with one.
    fn previous_change(&mut self) {
        let view = self.diff_view();
        if let Some(&line) = view.changes.iter().rev().find(|&&line| line < self.cursor) {
            self.jump_to(line);
            return;
        }
        let previous = (0..self.selected)
            .rev()
            .find(|&position| !self.diff_view_of(position).changes.is_empty());
        match previous {
            Some(position) => {
                self.select(position);
                if let Some(&last) = self.diff_view().changes.last() {
                    self.jump_to(last);
                }
            }
            None => self.message = Some("no earlier changes".to_string()),
        }
    }

    /// Moves the cursor to `line`, showing the line above it for context.
    fn jump_to(&mut self, line: usize) {
        self.cursor = line;
        self.scroll = line.saturating_sub(1);
    }

    fn page(&mut self, by: isize) {
        self.scroll = self.scroll.saturating_add_signed(by);
        self.move_cursor(self.cursor.saturating_add_signed(by));
    }

    /// Jumps to the next (or previous) line matching the search, across the listed
    /// files, wrapping around at the ends.
    fn find(&mut self, forward: bool) {
        let Some(query) = self.search.clone() else {
            self.message = Some("press / to search".to_string());
            return;
        };
        let matches: Vec<(usize, usize)> = (0..self.visible.len())
            .flat_map(|position| {
                let view = self.diff_view_of(position);
                view.texts
                    .iter()
                    .enumerate()
                    .filter(|(_, text)| {
                        text.as_deref()
                            .is_some_and(|t| !find_all(t, &query).is_empty())
                    })
                    .map(|(line, _)| (position, line))
                    .collect::<Vec<_>>()
            })
            .collect();
        if matches.is_empty() {
            self.message = Some(format!("no match for “{query}”"));
            return;
        }
        let here = (self.selected, self.cursor);
        let index = if forward {
            matches.iter().position(|&m| m > here).unwrap_or(0)
        } else {
            matches
                .iter()
                .rposition(|&m| m < here)
                .unwrap_or(matches.len() - 1)
        };
        let (position, line) = matches[index];
        self.select(position);
        self.focus = Focus::Diff;
        self.cursor = line;
        self.scroll = line.saturating_sub(self.diff_height / 2);
        self.message = Some(format!(
            "match {} of {} for “{query}”",
            index + 1,
            matches.len()
        ));
    }

    /// Moves to the file list, showing it again if `z` hid it.
    fn focus_files(&mut self) {
        self.focus = Focus::Files;
        self.show_files = true;
    }

    /// `z`: hides the file list, giving the diff the whole width, or shows it again.
    /// Hiding it from the list moves into the diff: the arrows must act on what is seen.
    fn toggle_files(&mut self) {
        self.show_files = !self.show_files;
        if !self.show_files {
            self.focus = Focus::Diff;
        }
    }

    /// Opens the note editor on the cursor's line, pre-filled with any note already
    /// there. From the file list it moves into the diff first.
    fn open_note(&mut self) {
        if self.focus == Focus::Files {
            self.focus = Focus::Diff;
            self.go_to_first_change();
        }
        let Some((path, anchor)) = self.cursor_anchor() else {
            self.message = Some("put the cursor on a code line to leave a note".to_string());
            return;
        };
        let here = (anchor.side, anchor.line);
        let existing = self.notes.at_line(&path, anchor.side, anchor.line);
        self.editing = Some(existing.map_or((here, here), |note| (note.first(), note.last())));
        self.start_input(Input::Note(
            existing.map(|note| note.text.clone()).unwrap_or_default(),
        ));
    }

    /// Opens the editor on the note about the change as a whole.
    fn open_general_note(&mut self) {
        let existing = self.notes.general().map(|note| note.text.clone());
        self.start_input(Input::General(existing.unwrap_or_default()));
    }

    fn save_general_note(&mut self, text: String) {
        let note = Note {
            draft: false,
            ..Note::on_pull_request(text)
        };
        if let Err(error) = self.notes.set(note) {
            self.message = Some(format!("could not save the note: {error:#}"));
        }
    }

    fn save_note(&mut self, text: String) {
        let range = self.editing.take();
        if let Some((first, last)) = range
            && first != last
        {
            let Some(file) = self.current() else {
                return;
            };
            // A note already on this range keeps the lines it was made with: built again
            // under other layers, a block picked in a decluttered view could come out
            // narrower.
            let note = match self.notes.find_block(&file.path, first, last) {
                Some(existing) => Note {
                    text: text.trim().to_string(),
                    draft: false,
                    ..existing.clone()
                },
                None => Note {
                    draft: false,
                    ..Note::block(file, self.layers, first, last, text)
                },
            };
            if let Err(error) = self.notes.set(note) {
                self.message = Some(format!("could not save the note: {error:#}"));
            }
            return;
        }
        // The line the editor was opened for, not wherever the cursor is now.
        let Some(((side, line), file)) = range.map(|(first, _)| first).zip(self.current()) else {
            return;
        };
        let Some(anchor) = self
            .diff_view()
            .anchors
            .into_iter()
            .flatten()
            .find(|anchor| (anchor.side, anchor.line) == (side, line))
        else {
            return;
        };
        let note = Note {
            path: file.path.clone(),
            side,
            line,
            end_side: None,
            end_line: None,
            old_lines: None,
            new_lines: None,
            code: anchor.code,
            text,
            review: None,
            draft: false,
        };
        if let Err(error) = self.notes.set(note) {
            self.message = Some(format!("could not save the note: {error:#}"));
        }
    }

    /// Copies all notes as one prompt to the clipboard and saves it next to the notes.
    fn export_notes(&mut self) {
        let all = self.notes.notes();
        let count = all.iter().filter(|note| !note.draft).count();
        if count == 0 {
            self.message = Some(if all.is_empty() {
                "no notes yet: press m on a diff line to add one".to_string()
            } else {
                "only drafts so far: open one with m to include it".to_string()
            });
            return;
        }
        let prompt = self.notes.prompt();
        let saved = self
            .notes
            .export_path()
            .filter(|path| fs::write(path, &prompt).is_ok());
        let copied = (self.clipboard)(&prompt);
        let plural = if count == 1 { "" } else { "s" };
        self.message = Some(match (copied, saved) {
            (true, Some(path)) => format!(
                "copied {count} note{plural} to the clipboard (also in {})",
                path.display()
            ),
            (true, None) => format!("copied {count} note{plural} to the clipboard"),
            (false, Some(path)) => format!("saved {count} note{plural} to {}", path.display()),
            (false, None) => "could not copy or save the notes; run `declutter notes`".to_string(),
        });
    }

    /// Asks for the current file to be opened at the cursor's line, or, from the file
    /// list, at its first change. A removed line opens at the nearest line still there.
    fn request_open(&mut self) {
        let Some(file) = self.current() else {
            return;
        };
        if file.status == ChangeStatus::Deleted {
            self.message = Some("the file was deleted; there is nothing to open".to_string());
            return;
        }
        let path = self.root.join(&file.path);
        let view = self.diff_view();
        let new_line = |anchor: &Option<Anchor>| {
            anchor
                .as_ref()
                .filter(|anchor| anchor.side == NoteSide::New)
                .map(|anchor| anchor.line)
        };
        let from = match self.focus {
            Focus::Diff => self.cursor,
            Focus::Files => view.changes.first().copied().unwrap_or(0),
        }
        .min(view.anchors.len());
        let line = view.anchors[from..]
            .iter()
            .find_map(new_line)
            .or_else(|| view.anchors[..from].iter().rev().find_map(new_line))
            .unwrap_or(1);
        self.open_request = Some((path, line));
    }

    /// The selected file's index into `files`, to tell whether a key changed the file.
    fn selected_file(&self) -> Option<usize> {
        self.visible.get(self.selected).copied()
    }

    /// `V`: starts a block at the cursor's line. From the file list it moves into the
    /// diff first.
    fn start_selection(&mut self) {
        if self.focus == Focus::Files {
            self.focus = Focus::Diff;
            self.go_to_first_change();
        }
        let Some((_, anchor)) = self.cursor_anchor() else {
            self.message = Some("put the cursor on a code line to select from it".to_string());
            return;
        };
        self.selection = self
            .selected_file()
            .map(|file| (file, (anchor.side, anchor.line)));
    }

    /// A key while a block is being selected: moving extends it, `m` notes it, `V` and
    /// Esc cancel it, and any other key cancels it and then does what it always does.
    fn handle_selecting_key(&mut self, key: KeyEvent) {
        if self.selection_start().is_none() {
            self.selection = None;
            self.act(key);
            return;
        }
        let extends = matches!(
            key.code,
            KeyCode::Char(
                'j' | 'k' | ' ' | 'b' | 'd' | 'u' | 'g' | 'G' | ']' | '[' | 'n' | 'N' | '/'
            ) | KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
        );
        match key.code {
            KeyCode::Esc | KeyCode::Char('V') => self.selection = None,
            KeyCode::Char('m') => self.open_block_note(),
            _ if extends => {
                self.act(key);
                self.settle_selection();
            }
            _ => {
                self.selection = None;
                self.act(key);
            }
        }
    }

    /// The line the selection started on, while its file is the selected one.
    fn selection_start(&self) -> Option<End> {
        self.selection
            .filter(|&(file, _)| Some(file) == self.selected_file())
            .map(|(_, start)| start)
    }

    /// After a key: cancels the selection if the file changed, focus left the diff or
    /// its start is no longer shown; otherwise keeps the cursor inside the start's hunk.
    fn settle_selection(&mut self) {
        let view = self.diff_view();
        let hunk = self
            .selection_start()
            .and_then(|start| self.start_line(&view, start))
            .filter(|_| self.focus == Focus::Diff)
            .and_then(|line| view.hunk_of[line]);
        let Some(hunk) = hunk else {
            self.selection = None;
            return;
        };
        let lines = || (0..view.hunk_of.len()).filter(|&i| view.hunk_of[i] == Some(hunk));
        if let (Some(first), Some(last)) = (lines().next(), lines().next_back()) {
            self.cursor = self.cursor.clamp(first, last);
            self.keep_cursor_visible();
        }
    }

    /// The pane line of the row `start` stands for.
    fn start_line(&self, view: &DiffView, start: End) -> Option<usize> {
        (0..view.lines.len()).find(|&i| {
            view.texts[i].is_some()
                && view.anchors[i]
                    .as_ref()
                    .is_some_and(|a| (a.side, a.line) == start)
        })
    }

    /// The first and last pane lines of the block, both standing for a line of the file.
    /// A cursor on a line with none of its own (a moved-block marker) stops at the
    /// nearest such line towards the start. A note's line belongs to the row it sits
    /// under, so a block that reaches up onto one starts at that row.
    fn selection_lines(&self, view: &DiffView) -> Option<(usize, usize)> {
        let start = self.start_line(view, self.selection_start()?)?;
        let cursor = self.cursor.min(view.anchors.len().saturating_sub(1));
        let has_code = |line: &usize| view.anchors[*line].is_some();
        if cursor >= start {
            Some((start, (start..=cursor).rev().find(has_code)?))
        } else {
            let top = (cursor..=start).find(has_code)?;
            let row = (0..=top).rev().find(|&line| view.texts[line].is_some())?;
            Some((row, start))
        }
    }

    /// The selection's two ends in file terms, in pane order.
    fn selection_ends(&self, view: &DiffView) -> Option<(End, End)> {
        let (top, bottom) = self.selection_lines(view)?;
        let end_at = |line: usize| view.anchors[line].as_ref().map(|a| (a.side, a.line));
        Some((end_at(top)?, end_at(bottom)?))
    }

    /// `-- BLOCK …` for the status line while a block is being selected.
    fn block_status(&self, view: &DiffView) -> Option<String> {
        let (first, last) = self.selection_ends(view)?;
        let note = Note::block(self.current()?, self.layers, first, last, "");
        // Split, not `lines()`, so a blank last line counts.
        let lines = note.code.split('\n').count();
        Some(format!(
            "-- BLOCK  {} ({lines} line{}) · j/k extend · m note · Esc cancel --",
            note.place().replace('`', ""),
            if lines == 1 { "" } else { "s" },
        ))
    }

    /// `m` while selecting: opens the editor on the block, pre-filled when that exact
    /// range already has a note.
    fn open_block_note(&mut self) {
        let ends = self.selection_ends(&self.diff_view());
        self.selection = None;
        let (Some((first, last)), Some(file)) = (ends, self.current()) else {
            return;
        };
        let existing = self.notes.find_block(&file.path, first, last);
        let text = existing.map(|note| note.text.clone()).unwrap_or_default();
        self.editing = Some((first, last));
        self.start_input(Input::Note(text));
    }

    fn cursor_anchor(&self) -> Option<(String, Anchor)> {
        self.cursor_anchor_in(&self.diff_view())
    }

    /// The file and line the cursor is on in `view`, the current file's diff pane.
    fn cursor_anchor_in(&self, view: &DiffView) -> Option<(String, Anchor)> {
        let path = self.current()?.path.clone();
        let anchor = view.anchors.get(self.cursor)?.clone()?;
        Some((path, anchor))
    }

    /// Marks the current file reviewed and moves on to the next unreviewed one, or
    /// clears the mark if it was already set.
    fn toggle_reviewed(&mut self) {
        let Some(&index) = self.visible.get(self.selected) else {
            return;
        };
        let reviewed = !self.store.is_reviewed(&self.files[index]);
        if let Err(error) = self.store.set_reviewed(&self.files[index], reviewed) {
            self.message = Some(format!("could not save review marks: {error:#}"));
        }
        if reviewed
            && let Some(next) = (self.selected + 1..self.visible.len())
                .find(|&position| !self.store.is_reviewed(&self.files[self.visible[position]]))
        {
            self.select(next);
        }
    }

    /// Reviewed and total counts over the listed files.
    pub fn review_progress(&self) -> (usize, usize) {
        let reviewed = self
            .visible
            .iter()
            .filter(|&&index| self.store.is_reviewed(&self.files[index]))
            .count();
        (reviewed, self.visible.len())
    }

    fn select(&mut self, index: usize) {
        let index = index.min(self.visible.len().saturating_sub(1));
        if index != self.selected {
            self.selected = index;
            self.go_to_first_change();
        }
    }

    fn move_cursor(&mut self, cursor: usize) {
        let last = self.diff_view().lines.len().saturating_sub(1);
        self.cursor = cursor.min(last);
        self.keep_cursor_visible();
    }

    fn keep_cursor_visible(&mut self) {
        let height = self.diff_height.max(1);
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + height {
            self.scroll = self.cursor + 1 - height;
        }
    }

    fn diff_view(&self) -> DiffView {
        self.diff_view_of(self.selected)
    }

    /// The diff pane's content for the file at `position` in the visible list.
    fn diff_view_of(&self, position: usize) -> DiffView {
        let message = |text: String| DiffView {
            lines: vec![Line::from(text).dim()],
            anchors: vec![None],
            texts: vec![None],
            hunk_of: vec![None],
            changes: Vec::new(),
        };
        let Some(file) = self.visible.get(position).map(|&index| &self.files[index]) else {
            return message(if self.files.is_empty() {
                "No changes.".to_string()
            } else {
                nothing_listed(self.layers)
            });
        };
        let view = file.view(self.layers);
        if file.detection == Detection::Binary {
            return message("Binary file not shown.".to_string());
        }
        if view.hunks.is_empty() {
            return message(format!(
                "No visible changes: {}.",
                empty_message(file, self.layers.into())
            ));
        }
        // Line numbers as wide as the largest shown, so no column goes to padding;
        // notes and moved-block markers start where the code does.
        let digits = view
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.rows)
            .flat_map(|row| [row.old_line, row.new_line])
            .flatten()
            .max()
            .unwrap_or(1)
            .to_string()
            .len();
        let indent = code_column(digits);

        let mut out = DiffView {
            lines: Vec::new(),
            anchors: Vec::new(),
            texts: Vec::new(),
            hunk_of: Vec::new(),
            changes: Vec::new(),
        };
        let push = |out: &mut DiffView,
                    line: Line<'static>,
                    anchor: Option<Anchor>,
                    text: Option<String>,
                    hunk: Option<usize>| {
            out.lines.push(line);
            out.anchors.push(anchor);
            out.texts.push(text);
            out.hunk_of.push(hunk);
        };
        let notes: Vec<&Note> = self
            .notes
            .notes()
            .into_iter()
            .filter(|note| note.path == file.path && !note.is_general())
            .collect();
        let shown = |hunk_index: usize, row_index: usize| {
            !(self.collapse_moves && self.moves.contains_key(&(position, hunk_index, row_index)))
        };
        // In one pass over the rows: which rows a block covers (they get the bar), and
        // the last row each note covers among the rows actually shown (it goes under it).
        let mut barred: Vec<Vec<bool>> = view
            .hunks
            .iter()
            .map(|hunk| vec![false; hunk.rows.len()])
            .collect();
        let mut last_shown: Vec<Option<(usize, usize)>> = vec![None; notes.len()];
        for (h, hunk) in view.hunks.iter().enumerate() {
            for (r, row) in hunk.rows.iter().enumerate() {
                let Some((side, line)) = end_of(row) else {
                    continue;
                };
                let visible = shown(h, r);
                for (note, last) in notes.iter().zip(&mut last_shown) {
                    if note.covers(side, line) {
                        barred[h][r] |= note.is_block();
                        if visible {
                            *last = Some((h, r));
                        }
                    }
                }
            }
        }
        let mut under: HashMap<(usize, usize), Vec<&Note>> = HashMap::new();
        for (note, last) in notes.iter().zip(last_shown) {
            if let Some(at) = last {
                under.entry(at).or_default().push(note);
            }
        }
        for (hunk_index, hunk) in view.hunks.iter().enumerate() {
            if hunk_index > 0 {
                push(&mut out, Line::from(""), None, None, None);
            }
            push(
                &mut out,
                Line::from(hunk.header()).fg(Color::Cyan),
                None,
                None,
                None,
            );
            let mut first_change = None;
            for (row_index, row) in hunk.rows.iter().enumerate() {
                let moved = self.moves.get(&(position, hunk_index, row_index));
                if let Some(moved) = moved
                    && moved.starts_block
                {
                    let marker = moved.describe(&file.path);
                    let hint = if self.collapse_moves {
                        "  (M to expand)"
                    } else {
                        ""
                    };
                    if self.collapse_moves && row.kind != RowKind::Context {
                        first_change.get_or_insert(out.lines.len());
                    }
                    push(
                        &mut out,
                        Line::from(format!("{}{marker}{hint}", " ".repeat(indent)))
                            .fg(Color::Cyan)
                            .italic(),
                        None,
                        None,
                        Some(hunk_index),
                    );
                }
                if moved.is_some() && self.collapse_moves {
                    continue;
                }
                if row.kind != RowKind::Context {
                    first_change.get_or_insert(out.lines.len());
                }
                let anchor = anchor_of(row);
                push(
                    &mut out,
                    row_line(
                        row,
                        digits,
                        barred[hunk_index][row_index],
                        moved.is_some(),
                        self.search.as_deref(),
                        &self.palette,
                        self.syntax,
                    ),
                    anchor.clone(),
                    Some(row.text.clone()),
                    Some(hunk_index),
                );
                if let Some(anchor) = anchor {
                    for note in under.get(&(hunk_index, row_index)).into_iter().flatten() {
                        for line in note_lines(note, self.diff_width, indent) {
                            push(&mut out, line, Some(anchor.clone()), None, Some(hunk_index));
                        }
                    }
                }
            }
            out.changes.extend(first_change);
        }
        out
    }
}

/// The narrowest the file list gets, so " Files " and a short name still fit.
const MIN_FILES_WIDTH: u16 = 12;

/// Where a row's code starts, after line numbers `digits` wide: both numbers with a
/// space after each, the sign, and the column for the block bar.
fn code_column(digits: usize) -> usize {
    2 * (digits + 1) + 2
}

/// A note under its line, indented `indent` to start under the code: its text wrapped
/// to the pane, a draft marked as one.
fn note_lines(note: &Note, width: usize, indent: usize) -> Vec<Line<'static>> {
    let label = if note.is_block() {
        format!("{} · ", note.label())
    } else {
        String::new()
    };
    let marker = if note.draft {
        format!("✎ draft · {label}")
    } else {
        format!("✎ {label}")
    };
    let width = width.saturating_sub(indent + 2).max(20);
    let style = if note.draft {
        Style::new().fg(Color::Yellow).italic()
    } else {
        Style::new().fg(Color::Yellow).bold()
    };
    let mut first = true;
    wrap(&format!("{marker}{}", note.text.trim()), width)
        .into_iter()
        .map(|text| {
            let indent = if first { indent } else { indent + 2 };
            first = false;
            Line::from(format!("{}{text}", " ".repeat(indent))).style(style)
        })
        .collect()
}

/// `text` broken into rows of at most `width` characters, at spaces where it can be,
/// keeping its own line breaks.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        for word in line.split(' ') {
            let row_len = row.chars().count();
            let word_len = word.chars().count();
            if row_len > 0 && row_len + 1 + word_len > width {
                rows.push(std::mem::take(&mut row));
            } else if row_len > 0 {
                row.push(' ');
            }
            row.push_str(word);
            while row.chars().count() > width {
                let rest: String = row.chars().skip(width).collect();
                rows.push(row.chars().take(width).collect());
                row = rest;
            }
        }
        rows.push(row);
    }
    rows
}

/// Byte ranges of `query` in `text`; case-insensitive unless the query has a capital.
fn find_all(text: &str, query: &str) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let sensitive = query.chars().any(char::is_uppercase);
    let (haystack, needle) = if sensitive {
        (text.to_string(), query.to_string())
    } else {
        (text.to_lowercase(), query.to_lowercase())
    };
    // Lower-casing can change byte lengths outside ASCII; fall back to exact matching then.
    if haystack.len() != text.len() {
        return text
            .match_indices(query)
            .map(|(at, found)| at..at + found.len())
            .collect();
    }
    haystack
        .match_indices(&needle)
        .map(|(at, found)| at..at + found.len())
        .collect()
}

/// The line a diff row stands for: a removed row by its old line, the others by their new one.
fn end_of(row: &Row) -> Option<End> {
    match row.kind {
        RowKind::Removed => Some((NoteSide::Old, row.old_line?)),
        RowKind::Added | RowKind::Context => Some((NoteSide::New, row.new_line?)),
    }
}

fn anchor_of(row: &Row) -> Option<Anchor> {
    let (side, line) = end_of(row)?;
    Some(Anchor {
        side,
        line,
        code: row.text.clone(),
    })
}

/// One diff row: line numbers `digits` wide, sign, and the code coloured by syntax (when
/// `syntax` is on and the file has a grammar), changed words and search matches.
fn row_line(
    row: &Row,
    digits: usize,
    bar: bool,
    moved: bool,
    search: Option<&str>,
    palette: &Palette,
    syntax: bool,
) -> Line<'static> {
    let number = |n: Option<usize>| n.map_or(" ".repeat(digits), |n| format!("{n:>digits$}"));
    let (sign, sign_colour, line, emphasis) = match (row.kind, moved) {
        (RowKind::Context, _) => (' ', Color::Reset, Style::new(), Style::new()),
        // Moved lines get their own tint: nothing about them changed but their place.
        (RowKind::Removed, true) => (
            '-',
            palette.moved_sign,
            palette.moved_away,
            palette.moved_away,
        ),
        (RowKind::Added, true) => (
            '+',
            palette.moved_sign,
            palette.moved_here,
            palette.moved_here,
        ),
        (RowKind::Removed, false) => (
            '-',
            palette.removed_sign,
            palette.removed,
            palette.removed_emphasis,
        ),
        (RowKind::Added, false) => (
            '+',
            palette.added_sign,
            palette.added,
            palette.added_emphasis,
        ),
    };
    let coloured = syntax && !row.syntax.is_empty();
    // Without syntax colours, colour the changed text itself so the change stands out.
    let style = if coloured || row.kind == RowKind::Context {
        line
    } else {
        line.fg(sign_colour)
    };
    let syntax_marks = row
        .syntax
        .iter()
        .filter(|_| coloured)
        .filter_map(|(range, class)| Some((range.clone(), palette.syntax(*class)?)));
    let marks: Vec<(Range<usize>, Style)> = syntax_marks
        .chain(row.emphasis.iter().map(|range| (range.clone(), emphasis)))
        .chain(
            search
                .map(|query| find_all(&row.text, query))
                .unwrap_or_default()
                .into_iter()
                .map(|range| (range, palette.search)),
        )
        .collect();
    let mut spans = vec![
        Span::styled(
            format!("{} {} ", number(row.old_line), number(row.new_line)),
            Style::new().add_modifier(Modifier::DIM),
        ),
        Span::styled(
            sign.to_string(),
            line.fg(sign_colour).add_modifier(Modifier::BOLD),
        ),
        if bar {
            Span::styled("▎", line.fg(Color::Yellow))
        } else {
            Span::styled(" ", line)
        },
    ];
    spans.extend(styled_segments(&row.text, style, &marks));
    Line::from(spans)
}

/// Splits `text` into spans, each styled by `base` patched with every layer covering it.
/// Later layers win where they overlap.
fn styled_segments(
    text: &str,
    base: Style,
    layers: &[(Range<usize>, Style)],
) -> Vec<Span<'static>> {
    let mut cuts: Vec<usize> = layers
        .iter()
        .flat_map(|(range, _)| [range.start, range.end])
        .filter(|&cut| cut < text.len() && text.is_char_boundary(cut))
        .chain([0, text.len()])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    cuts.windows(2)
        .map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            let style = layers
                .iter()
                .filter(|(range, _)| range.start <= start && end <= range.end)
                .fold(base, |style, (_, layer)| style.patch(*layer));
            Span::styled(text[start..end].replace('\t', "    "), style)
        })
        .collect()
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let [main, status, help] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let items: Vec<ListItem> = app
        .visible
        .iter()
        .map(|&index| {
            let file = &app.files[index];
            let visible = file.view(app.layers).hunks.len();
            let reviewed = app.store.is_reviewed(file);
            let mark = if reviewed { "✓ " } else { "  " };
            let noted = app
                .notes
                .notes()
                .iter()
                .filter(|note| note.path == file.path)
                .count();
            let noted = match noted {
                0 => String::new(),
                n => format!(" ✎{n}"),
            };
            let item = ListItem::new(format!("{mark}{} ({visible}){noted}", file_title(file)));
            if visible == 0 || reviewed {
                item.dim()
            } else {
                item
            }
        })
        .collect();
    // Every column the file list doesn't need goes to the diff: the list is as wide as
    // its longest entry and its borders, at most 30% of the screen, and none when hidden.
    let files_width = if app.show_files {
        let longest = items.iter().map(ListItem::width).max().unwrap_or(0) as u16;
        (longest + 2).max(MIN_FILES_WIDTH).min(main.width * 3 / 10)
    } else {
        0
    };
    let [files_area, diff_area] =
        Layout::horizontal([Constraint::Length(files_width), Constraint::Min(20)]).areas(main);
    if app.show_files {
        let mut list_state =
            ListState::default().with_selected((!app.visible.is_empty()).then_some(app.selected));
        frame.render_stateful_widget(
            List::new(items)
                .block(pane(" Files ".to_string(), app.focus == Focus::Files))
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
            files_area,
            &mut list_state,
        );
    }

    // Only a top line, for the titles: side borders would take columns from the code,
    // and the status line already closes the pane off below.
    let title = app
        .current()
        .map(|file| format!(" {} [{}] ", file.path, file.tag()))
        .unwrap_or_default();
    let title_width = Span::raw(title.as_str()).width();
    let mut diff_block = pane(title, app.focus == Focus::Diff).borders(Borders::TOP);
    // What is being reviewed, on the right of the same line: there whether or not the
    // file list is, and dropped before it would crowd out the file's path.
    if !app.title.is_empty() {
        let compared = Line::from(format!(" {} ", app.title)).right_aligned();
        if title_width + compared.width() + 2 <= diff_area.width as usize {
            diff_block = diff_block.title(compared);
        }
    }
    let diff_inner = diff_block.inner(diff_area);
    app.diff_height = diff_inner.height as usize;
    // Less the cursor's column.
    app.diff_width = diff_inner.width.saturating_sub(1) as usize;
    // Built once per frame: everything below that reads the diff pane reads this.
    let view = app.diff_view();
    app.cursor = app.cursor.min(view.lines.len().saturating_sub(1));
    app.scroll = app
        .scroll
        .min(view.lines.len().saturating_sub(app.diff_height));
    app.keep_cursor_visible();
    let selected = app.selection_lines(&view);
    let block_status = app.block_status(&view);
    let cursor_anchor = app.cursor_anchor_in(&view);
    let lines: Vec<Line> = view
        .lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let on_cursor = app.focus == Focus::Diff && i == app.cursor;
            let gutter = if on_cursor {
                Span::styled("▌", Style::new().fg(Color::Cyan))
            } else if selected.is_some_and(|(top, bottom)| (top..=bottom).contains(&i)) {
                Span::styled("▌", Style::new().fg(Color::Yellow))
            } else {
                Span::raw(" ")
            };
            let mut spans = vec![gutter];
            spans.extend(line.spans);
            Line::from(spans).style(line.style)
        })
        .collect();
    frame.render_widget(
        Paragraph::new(lines)
            .block(diff_block)
            .scroll((app.scroll.min(u16::MAX as usize) as u16, 0)),
        diff_area,
    );

    let (reviewed, listed) = app.review_progress();
    let summary = match (&app.input, &app.message) {
        (Some(Input::Note(_) | Input::General(_)), _) => {
            "Enter save · Alt+Enter new line · ← → Home End move · Esc cancel · empty removes"
                .to_string()
        }
        (Some(Input::Search(query)), _) => format!(
            "/{}   (Enter search · Esc cancel)",
            with_cursor(query, app.input_cursor)
        ),
        (None, Some(message)) => match block_status {
            Some(block) => format!("{block} · {message}"),
            None => message.clone(),
        },
        (None, None) => block_status.unwrap_or_else(|| {
            format!(
                "{}{} · {reviewed}/{listed} reviewed{}",
                drafts_status(&app.notes),
                Summary::new(&app.files, app.layers).status_line(app.layers),
                notes_status(&app.notes)
                    + &match (app.moved_blocks(), app.collapse_moves) {
                        (0, _) => String::new(),
                        (n, collapsed) => format!(
                            " · {n} moved block{}{}",
                            if n == 1 { "" } else { "s" },
                            if collapsed { " (collapsed)" } else { "" }
                        ),
                    }
            )
        }),
    };
    frame.render_widget(
        Paragraph::new(format!(" {summary}")).style(Style::new().add_modifier(Modifier::REVERSED)),
        status,
    );
    frame.render_widget(Paragraph::new(HELP).dim(), help);
    if let Some(Input::Note(text) | Input::General(text)) = &app.input {
        let block_title = if let Some((first, last)) = app.editing.filter(|(a, b)| a != b)
            && let Some(file) = app.current()
        {
            let place = Note::block(file, app.layers, first, last, "").place();
            Some(format!(" Note on {} ", place.replace('`', "")))
        } else {
            None
        };
        let title = match &app.input {
            Some(Input::General(_)) => " Note on the change as a whole ".to_string(),
            _ => match (block_title, cursor_anchor) {
                (Some(title), Some(_)) => title,
                (_, Some((path, anchor))) if anchor.side == NoteSide::Old => {
                    format!(" Note on {path}, removed line {} ", anchor.line)
                }
                (_, Some((path, anchor))) => format!(" Note on {path}:{} ", anchor.line),
                (_, None) => " Note ".to_string(),
            },
        };
        let width = diff_area.width.saturating_sub(4) as usize;
        let rows = wrap(&with_cursor(text, app.input_cursor), width);
        let height = (rows.len() as u16 + 2).min(diff_area.height);
        // Right under the cursor's line, where the eye already is — over the note being
        // edited — else above it, else at the bottom of the pane.
        let top = diff_area.y + 1;
        let bottom = diff_area.bottom().saturating_sub(1);
        let line = top + app.cursor.saturating_sub(app.scroll).min(u16::MAX as usize) as u16;
        let y = if line + 1 + height <= bottom + 1 {
            line + 1
        } else if line >= top + height {
            line - height
        } else {
            diff_area.bottom().saturating_sub(height)
        };
        let area = Rect {
            y,
            height,
            ..diff_area
        };
        let block = pane(title, true);
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        let text: Vec<Line> = rows.into_iter().map(Line::from).collect();
        frame.render_widget(
            Paragraph::new(text).fg(Color::Yellow),
            Rect {
                x: inner.x + 1,
                width: inner.width.saturating_sub(1),
                ..inner
            },
        );
    }
    if app.show_help {
        draw_help(frame);
    }
}

/// The `?` screen: every key, grouped in two columns, in a box over the viewer.
fn draw_help(frame: &mut Frame) {
    let columns: Vec<Vec<Line>> = KEYS
        .iter()
        .map(|groups| {
            let mut lines = Vec::new();
            for (group, keys) in groups.iter() {
                if !lines.is_empty() {
                    lines.push(Line::from(""));
                }
                lines.push(Line::from(*group).bold().fg(Color::Cyan));
                for (key, action) in *keys {
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {key:<12}"), Style::new().bold()),
                        Span::raw(*action),
                    ]));
                }
            }
            lines
        })
        .collect();
    let widths: Vec<u16> = columns
        .iter()
        .map(|lines| lines.iter().map(Line::width).max().unwrap_or(0) as u16)
        .collect();
    let rows = columns.iter().map(Vec::len).max().unwrap_or(0) as u16;
    // Both columns, a three-column gap, and the border with a column of padding.
    let area = centered(frame.area(), widths.iter().sum::<u16>() + 7, rows + 2);
    frame.render_widget(Clear, area);
    let block = pane(" Keys · any key closes ".to_string(), true);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [left, right] =
        Layout::horizontal([Constraint::Length(widths[0] + 4), Constraint::Min(0)]).areas(inner);
    let [left_column, right_column] = [left, right].map(|area| Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(1),
        ..area
    });
    let mut columns = columns.into_iter();
    for area in [left_column, right_column] {
        frame.render_widget(Paragraph::new(columns.next().unwrap_or_default()), area);
    }
}

/// Why no file is listed although files changed — the file layers left them all out —
/// and the key that brings them back.
fn nothing_listed(layers: Layers) -> String {
    use LayerMode::{Hidden, Only};
    match (layers.tests, layers.markdown) {
        (Only, Only) => "No test or Markdown files changed. Press a to show the other files.",
        (Only, _) => "No test files changed. Press T to show the other files.",
        (_, Only) => "No Markdown files changed. Press W to show the other files.",
        (Hidden, Hidden) => "Every changed file is a test or Markdown file. Press a to show them.",
        (Hidden, _) => "Every changed file is a test file. Press t to show tests.",
        _ => "Every changed file is a Markdown file. Press w to show Markdown files.",
    }
    .to_string()
}

/// `text` with a block cursor drawn `cursor` characters in.
fn with_cursor(text: &str, cursor: usize) -> String {
    let at = text
        .char_indices()
        .nth(cursor)
        .map_or(text.len(), |(i, _)| i);
    format!("{}█{}", &text[..at], &text[at..])
}

/// " · 3 notes", for the end of the status line.
fn notes_status(notes: &NoteStore) -> String {
    match notes.notes().len() {
        0 => String::new(),
        n => format!(" · {n} note{}", if n == 1 { "" } else { "s" }),
    }
}

/// "✎ 2 drafts to read — m on a line, P for the whole change · ", for the start of the
/// status line: drafts are never posted until opened, so they must not go unnoticed
/// where a narrow terminal cuts the line short.
fn drafts_status(notes: &NoteStore) -> String {
    let drafts: Vec<&Note> = notes
        .notes()
        .into_iter()
        .filter(|note| note.draft)
        .collect();
    let general = drafts.iter().any(|note| note.is_general());
    let on_lines = drafts.len() - usize::from(general);
    let keys = match (on_lines, general) {
        (0, false) => return String::new(),
        (0, true) => "P for the whole change",
        (1, false) => "m on its line",
        (_, false) => "m on each line",
        (_, true) => "m on a line, P for the whole change",
    };
    let count = drafts.len();
    format!(
        "✎ {count} draft{} to read — {keys} · ",
        if count == 1 { "" } else { "s" }
    )
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let [area] = Layout::horizontal([Constraint::Length(width.min(area.width))])
        .flex(Flex::Center)
        .areas(area);
    let [area] = Layout::vertical([Constraint::Length(height.min(area.height))])
        .flex(Flex::Center)
        .areas(area);
    area
}

/// A bordered pane; the focused one is drawn in colour so it is clear where the arrows go.
fn pane(title: String, focused: bool) -> Block<'static> {
    let block = Block::bordered().title(title);
    if focused {
        block
            .border_style(Style::new().fg(Color::Cyan))
            .title_style(Style::new().bold())
    } else {
        block.border_style(Style::new().add_modifier(Modifier::DIM))
    }
}

/// Pipes text into the platform's clipboard tool, whichever is installed.
fn system_clipboard(text: &str) -> bool {
    let tools: [(&str, &[&str]); 3] = [
        ("pbcopy", &[]),
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
    ];
    tools.iter().any(|(program, args)| {
        let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let written = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        child.wait().is_ok_and(|status| status.success()) && written
    })
}

pub fn run(
    files: Vec<FileReview>,
    layers: Layers,
    store: ReviewStore,
    notes: NoteStore,
    root: PathBuf,
    title: String,
    syntax: bool,
) -> Result<NoteStore> {
    let mut app = App::with_stores(files, layers, store, notes);
    app.root = root;
    app.title = title;
    app.palette = Palette::detect();
    app.syntax = syntax;
    ratatui::run(|terminal: &mut DefaultTerminal| -> Result<()> {
        while !app.quit {
            terminal.draw(|frame| draw(frame, &mut app))?;
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                app.handle_key(key);
            }
            if let Some((path, line)) = app.open_request.take() {
                app.message = open_in_editor(terminal, &path, line).err();
            }
        }
        Ok(())
    })?;
    Ok(app.notes)
}

/// Opens `path` at `line` in `$VISUAL` / `$EDITOR`. A terminal editor takes over the
/// screen until it exits; anything else is launched alongside the viewer.
fn open_in_editor(
    terminal: &mut DefaultTerminal,
    path: &std::path::Path,
    line: usize,
) -> Result<(), String> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .ok()
        .filter(|value| !value.trim().is_empty());
    let command = editor_command(editor.as_deref(), path, line);
    let mut process = Command::new(&command.program);
    process.args(&command.args);
    let failed = |error: std::io::Error| format!("could not start `{}`: {error}", command.program);
    if command.in_terminal {
        ratatui::restore();
        let status = process.status();
        *terminal = ratatui::init();
        status.map_err(failed)?;
    } else {
        process
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
    }
    Ok(())
}
