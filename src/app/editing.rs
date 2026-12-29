//! nerd's own editor in the file block: the file the preview shows is drawn from its buffer, a click or an explicit
//! open gives it the keys, and nothing typed or pasted while it has them reaches a pane.

use std::path::Path;

use super::*;
use crate::edit::{Bar, Buffer, Caret, Looked, Pos, Refused, Save, Stamp};

/// A save's answer from the worker: the file, the serial of the text it wrote, and what came of it.
pub(super) type Saved = (PathBuf, u64, Result<Stamp, Refused>);

/// How long "Saved" stays on the status line.
const SAID: Duration = Duration::from_secs(2);
/// How often the shown file is looked at on disk.
const LOOK: Duration = Duration::from_secs(1);
/// Two clicks this close are a double click.
const CLICKS: Duration = Duration::from_millis(350);

pub(super) fn save_work(jobs: Vec<Save>) -> Vec<Saved> {
    jobs.into_iter().map(|s| (s.path.clone(), s.serial, crate::edit::save(&s))).collect()
}

pub(super) fn save_failed(s: &Save) -> Option<Saved> {
    Some((s.path.clone(), s.serial, Err(Refused::Failed("the save failed; the log says why".into()))))
}

/// The editor's keys for the keys help (⌥+K); `edit_key` is what they do.
pub(crate) const EDIT_KEYS: &[(&str, &str)] = &[
    ("click in the text", "the caret goes there and the keys come to the text"),
    ("⌃+S", "save"),
    ("⌃+Z, ⌃+Y", "undo, redo (also ⌃+shift+Z or ⌘+shift+Z where the terminal tells it apart)"),
    ("⌃+C, ⌃+X, ⌃+V", "copy, cut (the line when nothing is selected), paste"),
    ("⌃+F, ⌃+R", "find, replace; in the bar enter goes to the next match, ↑ and ↓ either way, tab to the other field"),
    ("F3, shift+F3", "the next match, the one before"),
    ("⌃+G", "go to a line, or line:column"),
    ("⌥+← ⌥+→", "a word left, right; with shift they select"),
    ("⌥+backspace, ⌥+delete", "delete the word before, after the caret"),
    ("⌃+A, ⌃+E", "start, end of the line; ⌘+← and ⌘+→ in Ghostty"),
    ("⌃+U, ⌃+K", "delete to the start, to the end of the line; ⌘+backspace in Ghostty is the first"),
    ("tab, shift+tab", "indent; the selection's lines, or the line, a step in, a step out"),
    ("⌃+/", "comment the lines out, and back in"),
    ("⌃+D", "duplicate the lines; ⌥+shift+↑ ⌥+shift+↓ too"),
    ("⌥+↑ ⌥+↓", "move the lines up, down"),
    ("⌘+A", "select all, where the terminal passes it"),
    ("shift with a move", "select"),
    ("esc", "clear the selection, close the bar, then back to the tree"),
];

/// The keys of a chord: Control, or Command where the terminal passes it, never with Option.
fn chord(k: &KeyEvent) -> Option<char> {
    let held = k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER) && !k.modifiers.contains(KeyModifiers::ALT);
    match k.code {
        KeyCode::Char(c) if held => Some(crate::keys::latin(c)),
        _ => None,
    }
}

impl App {
    /// nerd's own editor edits text files: `editor` in config.json names no nvim, vim or vi.
    pub(super) fn nerd_editor(&self) -> bool {
        super::editor::kind_of(self.cfg.editor.split_whitespace().next()).is_none()
    }

    /// The active tab is set to another account: nerd's editor edits nothing there.
    fn edit_refused(&self) -> bool {
        matches!(self.block_isolation(self.active).files, crate::policy::Files::Account(_))
    }

    /// The buffer of the file the active space's preview shows, by its key in `edits`, while nerd's editor shows it.
    pub(crate) fn edit_shown(&self) -> Option<PathBuf> {
        self.edit_ready().filter(|r| !r.2).map(|r| r.0)
    }

    /// The file the preview shows in a view of its own (a table, rendered markdown) while nerd's editor holds its
    /// buffer: a click on that view opens it to edit.
    pub(super) fn edit_under_view(&self) -> Option<(PathBuf, PathBuf)> {
        self.edit_ready().filter(|r| r.2).map(|r| (r.0, r.1))
    }

    /// The buffer nerd's editor holds for the file the preview shows: its key, the path the tree shows it under, and
    /// whether a view of its own covers it.
    fn edit_ready(&self) -> Option<(PathBuf, PathBuf, bool)> {
        use crate::preview::{Kind, Lang};
        if !self.nerd_editor() || !self.preview_shown() || self.block_shows_editor() || self.edit_refused() {
            return None;
        }
        let f = self.files()?;
        let shown = f.edit.as_ref()?;
        let key = shown.file.as_ref().ok()?;
        let p = f.tree.as_ref()?.shown_preview()?;
        let text = !matches!(p.kind, Kind::Text { lang: Lang::Diff, .. } | Kind::Image { .. } | Kind::Binary { .. } | Kind::Dir(_) | Kind::Note(_));
        // A view of its own (a table, rendered markdown) stays until the file is opened to edit.
        let view = matches!(p.kind, Kind::Styled { .. }) && f.opened.as_ref() != Some(&shown.shown);
        (p.path == shown.shown && text && self.edits.contains_key(key)).then(|| (key.clone(), shown.shown.clone(), view))
    }

    /// The editor is on screen: its file, and the rows and columns of its text.
    fn edit_view(&self) -> Option<(PathBuf, usize, usize)> {
        let r = self.view.edit_rect?;
        let key = self.edit_shown()?;
        let gut = crate::edit::gutter(self.edits.get(&key)?);
        Some((key, crate::edit::text_rows(r), r.width.saturating_sub(gut) as usize))
    }

    /// Why the text file the preview shows is not edited here: the line on top of it.
    pub(super) fn edit_reason(&self) -> Option<String> {
        if !self.nerd_editor() || !self.preview_shown() || self.block_shows_editor() {
            return None;
        }
        let f = self.files()?;
        let shown = f.edit.as_ref()?;
        let p = f.tree.as_ref()?.shown_preview()?;
        if p.path != shown.shown {
            return None;
        }
        if self.edit_refused() {
            return Some(super::editor::ACCOUNT.into());
        }
        shown.file.as_ref().err().cloned()
    }

    /// With nerd's editor chosen, an editor pane left in the block under the preview still marks its unsaved files
    /// `✎`: the line on top of the content that says whose marks those are and how to reach it.
    pub(super) fn pane_editor_note(&self) -> Option<String> {
        if !self.nerd_editor() || !self.preview_covers_editor() {
            return None;
        }
        let n = self.files()?.editors.modified.values().flatten().collect::<std::collections::BTreeSet<_>>().len();
        (n > 0).then(|| format!("An editor pane of this block has unsaved changes in {n} file{}, marked ✎. Back to editor in the tree's menu shows it.", if n == 1 { "" } else { "s" }))
    }

    /// The files with unsaved changes in nerd's editor, under every name a block shows them by: `✎` in the tree.
    pub(super) fn edit_marks(&self) -> std::collections::HashSet<PathBuf> {
        let dirty = |k: &PathBuf| self.edits.get(k).is_some_and(Buffer::dirty);
        let mut out: std::collections::HashSet<PathBuf> = self.edits.iter().filter(|(_, b)| b.dirty()).map(|(k, _)| k.clone()).collect();
        for sp in &self.spaces {
            if let Some(EditShown { shown, file: Ok(k) }) = &sp.files.edit
                && dirty(k)
            {
                out.insert(shown.clone());
            }
        }
        out
    }

    /// Drops what no block shows and nothing needs: a clean buffer, and carets on buffers gone.
    pub(super) fn drop_clean_buffers(&mut self) {
        let shown: std::collections::HashSet<PathBuf> = self.spaces.iter().filter_map(|s| s.files.edit.as_ref()?.file.as_ref().ok().cloned()).collect();
        self.edits.retain(|k, b| b.dirty() || b.saving.is_some() || shown.contains(k));
        for sp in &mut self.spaces {
            sp.files.carets.retain(|k, _| self.edits.contains_key(k));
        }
    }

    /// Enter, a double click, Open in editor, ⌥+E or Ctrl+click on a text file while the editor is nerd's: the file shows
    /// in the preview from its buffer and the keys go to it, at `line` when one is named.
    pub(super) fn edit_open(&mut self, path: PathBuf, line: Option<u32>) {
        if self.edit_refused() {
            self.notice = Some(super::editor::ACCOUNT.into());
            return;
        }
        let word = self.cfg.editor.split_whitespace().next().unwrap_or_default().to_string();
        if !word.is_empty() {
            self.tell_unsupported(Some(format!("the editor {word} is not supported; using nerd's editor")));
        }
        // An SVG is edited as its source.
        if crate::preview::is_svg(&path)
            && let Some(t) = self.tree_mut()
            && !t.svg_source()
        {
            t.toggle_svg_source();
        }
        let real = path.canonicalize().unwrap_or_else(|_| path.clone());
        let Some(f) = self.files_mut() else { return };
        // With File preview off the preview opens for this file.
        f.over = true;
        f.unreachable = None;
        f.goto = Some((real, line));
        f.opened = Some(path.clone());
        self.focus = Focus::Edit;
        self.dirty = true;
        self.file_chosen(path);
        // Shown already: the caret goes there now.
        self.edit_arrived();
    }

    /// The preview loaded the file the tree shows under `shown`, and what nerd's editor made of it: a buffer (one that
    /// exists for its file is kept), why it cannot edit it, or nothing for a file it does not take.
    pub(super) fn edit_loaded(&mut self, shown: PathBuf, edit: Option<Result<Box<Buffer>, String>>) -> bool {
        let file = match edit {
            None => None,
            Some(Ok(b)) => {
                let key = b.path.clone();
                self.edits.entry(key.clone()).or_insert(*b);
                self.git.ask(super::lifecycle::GitAsk::Committed(key.clone()));
                Some(Ok(key))
            }
            Some(Err(why)) => Some(Err(why)),
        };
        let before = (self.edit_shown(), self.edit_reason());
        let Some(f) = self.files_mut() else { return false };
        if f.opened.as_ref().is_some_and(|o| *o != shown) {
            f.opened = None;
        }
        f.edit = file.map(|file| EditShown { shown, file });
        self.edit_arrived();
        // What shows changed: a buffer under a view of its own changes nothing on screen.
        before != (self.edit_shown(), self.edit_reason())
    }

    /// An explicit open waiting for its file: the caret goes to its line once the file shows; a file that cannot be
    /// edited gives the keys back to the tree.
    fn edit_arrived(&mut self) {
        let Some((want, line)) = self.files().and_then(|f| f.goto.clone()) else { return };
        let Some(shown) = self.files().and_then(|f| f.edit.as_ref()).map(|e| (e.shown.clone(), e.file.clone())) else { return };
        if shown.0.canonicalize().unwrap_or_else(|_| shown.0.clone()) != want {
            return;
        }
        if let Some(f) = self.files_mut() {
            f.goto = None;
        }
        match shown.1 {
            Ok(key) => {
                self.edit_look();
                let rows = self.view.edit_rect.map_or(20, crate::edit::text_rows);
                let Some(b) = self.edits.get(&key) else { return };
                let Some(f) = self.spaces.get_mut(self.active).map(|s| &mut s.files) else { return };
                let c = f.carets.entry(key).or_default();
                if let Some(l) = line {
                    c.go(b.clamp(Pos::new(l.saturating_sub(1) as usize, 0)), false);
                    (c.top, c.sub) = (c.pos.line.saturating_sub(rows / 2), 0);
                }
            }
            Err(_) if self.focus == Focus::Edit => self.focus = Focus::Tree,
            Err(_) => {}
        }
    }

    /// Runs `f` on the shown buffer and this block's caret on it, with the text's rows and columns, then keeps the
    /// caret in sight and every other block's caret on that buffer in its place.
    pub(super) fn with_edit<R>(&mut self, f: impl FnOnce(&mut Buffer, &mut Caret, usize) -> R) -> Option<R> {
        let (key, rows, cols) = self.edit_view()?;
        let wrap = self.edit_wrap(cols);
        let App { edits, spaces, active, .. } = self;
        let b = edits.get_mut(&key)?;
        let c = spaces.get_mut(*active)?.files.carets.entry(key.clone()).or_default();
        c.wrap = wrap;
        // the text may be another since this caret was last in it
        (c.pos, c.anchor) = (b.clamp(c.pos), c.anchor.map(|a| b.clamp(a)));
        let out = f(b, c, rows);
        *c = Caret { pos: b.clamp(c.pos), anchor: c.anchor.map(|a| b.clamp(a)), ..*c };
        c.follow(b, rows, cols);
        if let Some(change) = b.take_change() {
            for (si, sp) in spaces.iter_mut().enumerate() {
                if si != *active
                    && let Some(other) = sp.files.carets.get_mut(&key)
                {
                    other.shift(change, b);
                }
            }
            if self.edit_said.as_ref().is_some_and(|(p, ..)| *p == key) {
                self.edit_said = None;
            }
        }
        self.dirty = true;
        Some(out)
    }

    /// The columns long lines wrap at in a text `cols` wide (the caret needs one after the last), as Wrap long lines says.
    pub(crate) fn edit_wrap(&self, cols: usize) -> Option<usize> {
        self.cfg.preview_wrap.then(|| cols.saturating_sub(1).max(1))
    }

    /// Something the status line says for a moment.
    pub(super) fn say(&mut self, key: PathBuf, what: String) {
        self.edit_said = Some((key, what, Some(Instant::now() + SAID)));
        self.dirty = true;
    }

    /// Moves the caret to where `f` says, with `shift` selecting on the way.
    fn edit_go(&mut self, shift: bool, f: impl FnOnce(&Buffer, &Caret) -> Pos) {
        self.with_edit(|b, c, _| {
            b.seal();
            let to = f(b, c);
            c.go(to, shift);
            c.want = None;
        });
    }

    /// Deletes the selection, else from where `f` says to the caret, on either side of it.
    fn edit_delete(&mut self, f: impl FnOnce(&Buffer, Pos) -> Pos) {
        self.with_edit(|b, c, _| {
            let (a, z) = c.selection().unwrap_or_else(|| (f(b, c.pos), c.pos));
            let end = b.edit(a, z, "", c.pos, false);
            c.go(end, false);
            c.want = None;
        });
    }

    /// Comments the lines out or back in, or says the file's kind has no comments nerd knows.
    fn edit_comment(&mut self) {
        let Some(key) = self.edit_shown() else { return };
        if self.with_edit(|b, c, _| b.comment(c)) == Some(false) {
            self.say(key, "no comments known for this kind of file".into());
        }
    }

    /// Puts `text` in place of the selection, or at the caret.
    pub(super) fn edit_insert(&mut self, text: &str, typed: bool) {
        self.with_edit(|b, c, _| {
            let (a, z) = c.selection().unwrap_or((c.pos, c.pos));
            let end = b.edit(a, z, text, c.pos, typed && a == z);
            c.go(end, false);
            c.want = None;
        });
    }

    /// A key while nerd's editor has the keys. With the editor not on screen every key but Escape is dropped.
    pub(super) fn edit_key(&mut self, k: KeyEvent) {
        self.dirty = true;
        if self.edit_view().is_none() {
            if k.code == KeyCode::Esc && self.tree_drawn() {
                self.edit_leave();
            }
            return;
        }
        if self.find_key(k) {
            return;
        }
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let command = k.modifiers.contains(KeyModifiers::SUPER);
        let line_start = |b: &Buffer, p: Pos| if p.col == 0 { b.left(p) } else { Pos::new(p.line, 0) };
        let line_end = |b: &Buffer, p: Pos| if p.col >= b.line_len(p.line) { b.right(p) } else { Pos::new(p.line, b.line_len(p.line)) };
        if let Some(c) = chord(&k) {
            // Ghostty sends Command + Left, Right and Backspace as Control + A, E and U, as Mac text fields take them.
            match c {
                'a' if command => self.edit_select_all(),
                'a' if !command => self.edit_go(shift, |b, c| b.home(c.pos)),
                'e' if !command => self.edit_go(shift, |b, c| Pos::new(c.pos.line, b.line_len(c.pos.line))),
                'u' if !command => self.edit_delete(line_start),
                'k' if !command => self.edit_delete(line_end),
                's' => self.edit_save(),
                'z' if shift => self.edit_redo(),
                'z' => self.edit_undo(),
                'y' => self.edit_redo(),
                'c' => self.edit_copy(false),
                'x' => self.edit_copy(true),
                'v' => self.edit_paste_clipboard(),
                'f' => self.edit_act(Action::EditFind),
                'r' if !command => self.edit_act(Action::EditReplace),
                'g' if command => self.edit_act(if shift { Action::EditFindPrev } else { Action::EditFindNext }),
                'g' => self.edit_act(Action::EditGoLine),
                'd' => self.edit_act(Action::EditDuplicate),
                // without the kitty protocol Control + / arrives as Control + 7
                '/' | '7' => self.edit_act(Action::EditComment),
                _ => {}
            }
            return;
        }
        // Option or Control with an arrow or a delete: by words; Option with up and down: the lines themselves.
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let word = alt || k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            // Ghostty sends Option + Left and Right as ESC b and ESC f, as a shell takes them.
            KeyCode::Char('b') if alt => self.edit_go(shift, |b, c| b.word_left(c.pos)),
            KeyCode::Char('f') if alt => self.edit_go(shift, |b, c| b.word_right(c.pos)),
            KeyCode::Left if word => self.edit_go(shift, |b, c| b.word_left(c.pos)),
            KeyCode::Right if word => self.edit_go(shift, |b, c| b.word_right(c.pos)),
            KeyCode::Up | KeyCode::Down if alt && shift => {
                self.with_edit(|b, c, _| b.duplicate(c, k.code == KeyCode::Up));
            }
            KeyCode::Up | KeyCode::Down if alt => {
                self.with_edit(|b, c, _| b.move_lines(c, k.code == KeyCode::Down));
            }
            KeyCode::Backspace if word => self.edit_delete(|b, p| b.word_left(p)),
            KeyCode::Delete if word => self.edit_delete(|b, p| b.word_right(p)),
            // Command with an arrow or Backspace as in a Mac text field: the line's ends, the file's ends, the line up to the caret
            KeyCode::Backspace if command => self.edit_delete(line_start),
            KeyCode::Left if command => self.edit_go(shift, |b, c| b.home(c.pos)),
            KeyCode::Right if command => self.edit_go(shift, |b, c| Pos::new(c.pos.line, b.line_len(c.pos.line))),
            KeyCode::Up if command => self.edit_go(shift, |_, _| Pos::default()),
            KeyCode::Down if command => self.edit_go(shift, |b, _| b.end()),
            KeyCode::Home if word => self.edit_go(shift, |_, _| Pos::default()),
            KeyCode::End if word => self.edit_go(shift, |b, _| b.end()),
            KeyCode::Home => self.edit_go(shift, |b, c| b.home(c.pos)),
            KeyCode::End => self.edit_go(shift, |b, c| Pos::new(c.pos.line, b.line_len(c.pos.line))),
            KeyCode::Left => self.edit_go(shift, |b, c| c.selection().filter(|_| !shift).map_or_else(|| b.left(c.pos), |s| s.0)),
            KeyCode::Right => self.edit_go(shift, |b, c| c.selection().filter(|_| !shift).map_or_else(|| b.right(c.pos), |s| s.1)),
            KeyCode::F(3) => self.find_step(shift),
            KeyCode::Esc => {
                let selected = self.with_edit(|_, c, _| {
                    let some = c.selection().is_some();
                    c.anchor = None;
                    some
                });
                let selected = selected.unwrap_or(false);
                if !selected && self.finder().is_some() {
                    self.find_close();
                } else if !selected {
                    self.edit_leave();
                }
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                self.with_edit(|b, c, rows| {
                    b.seal();
                    let want = c.aim(b);
                    let page = rows.max(1) as isize;
                    let n = match k.code {
                        KeyCode::Up => -1,
                        KeyCode::Down => 1,
                        KeyCode::PageUp => -page,
                        _ => page,
                    };
                    let to = c.vertical(b, n, want);
                    c.go(to, shift);
                    c.want = Some(want);
                });
            }
            KeyCode::Enter => {
                self.with_edit(|b, c, _| b.enter(c));
            }
            KeyCode::BackTab => self.edit_act(Action::EditOutdent),
            KeyCode::Tab if shift => self.edit_act(Action::EditOutdent),
            KeyCode::Tab => {
                // a selection over a line's end moves its lines; within a line it gives way, as to any key
                let lines = self.with_edit(|b, c, _| c.selection().is_some_and(|(a, z)| a.line != z.line).then(|| b.shift_lines(c, false)).is_some());
                if lines == Some(false) {
                    let indent = self.with_edit(|b, _, _| b.indent()).unwrap_or_default();
                    self.edit_insert(&indent, false);
                }
            }
            KeyCode::Backspace => self.edit_delete(|b, p| b.back(p)),
            KeyCode::Delete => self.edit_delete(|b, p| b.right(p)),
            KeyCode::Char(ch) if !alt => {
                let mut tmp = [0u8; 4];
                let text = ch.encode_utf8(&mut tmp);
                let out = self.with_edit(|b, c, _| {
                    let from = b.close_at(c.pos, ch);
                    let steps = c.selection().is_none() && from != c.pos;
                    if steps {
                        let end = b.edit(from, c.pos, text, c.pos, false);
                        c.go(end, false);
                    }
                    steps
                });
                if out == Some(false) {
                    self.edit_insert(text, true);
                }
            }
            _ => {}
        }
    }

    /// Escape with nothing selected: the keys go to the tree's rows.
    fn edit_leave(&mut self) {
        if let Some(t) = self.tree_mut() {
            t.show_rows();
        }
        self.focus = if self.tree().is_some() { Focus::Tree } else { Focus::Panes };
    }

    /// A paste while nerd's editor has the keys: its text as it is, its line breaks the file's; dropped while the
    /// editor is not on screen.
    pub(super) fn edit_paste(&mut self, s: &str) {
        if self.edit_view().is_none() {
            return;
        }
        if self.find_paste(s) {
            return;
        }
        let text = s.replace("\r\n", "\n").replace('\r', "\n");
        self.edit_insert(&text, false);
    }

    /// Control + V: the Mac's clipboard, read on the press, for a window on this Mac only.
    fn edit_paste_clipboard(&mut self) {
        let Some(key) = self.edit_shown() else { return };
        if self.caps.machine.is_some() {
            self.edit_said = Some((key, "Command + V pastes here".into(), Some(Instant::now() + SAID)));
            return;
        }
        match crate::select::paste() {
            Some(text) => self.edit_paste(&text),
            None => self.edit_said = Some((key, "the clipboard could not be read".into(), Some(Instant::now() + SAID))),
        }
    }

    /// Copy, or cut: the selection, else for a cut the caret's whole line; onto the clipboard.
    fn edit_copy(&mut self, cut: bool) {
        let text = self.with_edit(|b, c, _| {
            let (a, z) = match c.selection() {
                Some(s) => s,
                None if cut => {
                    let l = c.pos.line;
                    if l + 1 < b.lines.len() { (Pos::new(l, 0), Pos::new(l + 1, 0)) } else { (Pos::new(l, 0), Pos::new(l, b.line_len(l))) }
                }
                None => return String::new(),
            };
            let text = b.text(a, z);
            if cut {
                let end = b.edit(a, z, "", c.pos, false);
                c.go(end, false);
            }
            text
        });
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            self.to_client.extend(crate::select::copy(&text));
            self.toast = Some(format!("copied: {} chars", text.chars().count()));
        }
    }

    fn edit_select_all(&mut self) {
        self.with_edit(|b, c, _| {
            c.anchor = Some(Pos::default());
            c.pos = b.end();
        });
    }

    fn edit_undo(&mut self) {
        self.with_edit(|b, c, _| {
            if let Some(p) = b.undo() {
                c.go(b.clamp(p), false);
            }
        });
    }

    fn edit_redo(&mut self) {
        self.with_edit(|b, c, _| {
            if let Some(p) = b.redo() {
                c.go(b.clamp(p), false);
            }
        });
    }

    /// Control + S or Save: the buffer goes to the save worker, which writes it only over the file it was read from.
    pub(super) fn edit_save(&mut self) {
        let Some(key) = self.edit_shown() else { return };
        let Some(b) = self.edits.get_mut(&key) else { return };
        let said = if b.saving.is_some() {
            "saving…"
        } else if !b.dirty() {
            "no changes to save"
        } else {
            b.saving = Some(key.clone());
            b.seal();
            self.saves.ask(Save { path: key.clone(), bytes: b.bytes(), base: Some(b.disk), mode: b.mode, serial: b.serial() });
            return;
        };
        self.edit_said = Some((key, said.into(), Some(Instant::now() + SAID)));
        self.dirty = true;
    }

    /// Discard changes and Take from disk: the file as it is on disk now, as one step undo can take back. A file that
    /// cannot be taken (too large, not text, unreadable) leaves the buffer as it is and says why. A file gone takes
    /// the buffer once its deleted bar was shown; before that the bar comes, so unsaved text never goes unseen.
    pub(super) fn edit_discard(&mut self) {
        let Some(key) = self.edit_shown() else { return };
        self.dirty = true;
        let caret = self.files().and_then(|f| f.carets.get(&key)).map_or(Pos::default(), |c| c.pos);
        let Some(b) = self.edits.get_mut(&key) else { return };
        let why = match Stamp::read(&key) {
            Ok((stamp, bytes)) => b.reload(&bytes, stamp, caret).err().map(String::from),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && (!b.dirty() || b.bar == Some(Bar::Deleted)) => {
                self.edits.remove(&key);
                crate::log::info("unsaved changes discarded in nerd's editor; the file is gone from disk");
                return;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                b.bar = Some(Bar::Deleted);
                crate::log::info("a file with unsaved edits in nerd's editor was deleted on disk");
                return;
            }
            Err(e) => Some(crate::preview::why_unreadable(&e)),
        };
        if let Some(why) = why {
            crate::log::info("the file on disk was not taken in nerd's editor; the unsaved edits stay");
            self.edit_said = Some((key, format!("not taken from disk: {why}"), None));
            return;
        }
        if let Some(change) = b.take_change() {
            for sp in &mut self.spaces {
                if let Some(c) = sp.files.carets.get_mut(&key) {
                    c.shift(change, b);
                }
            }
        }
        self.edit_said = None;
        crate::log::info("unsaved changes discarded in nerd's editor");
    }

    /// The save worker's answers: a written file is clean at what was written, a refused one stays unsaved and says why.
    pub(super) fn take_saves(&mut self) -> bool {
        let mut changed = false;
        for (path, serial, r) in self.saves.take().collect::<Vec<_>>() {
            // by the path it writes: the tree may have renamed the file since
            let Some((key, b)) = self.edits.iter_mut().find(|(_, b)| b.saving.as_ref() == Some(&path)) else { continue };
            let key = key.clone();
            b.saving = None;
            let said = match r {
                Ok(stamp) => {
                    b.saved_as(serial, stamp);
                    crate::log::info("file saved in nerd's editor");
                    ("Saved".to_string(), Some(Instant::now() + SAID))
                }
                Err(e) => {
                    crate::log::warn(&format!("save refused in nerd's editor: {}", e.say()));
                    b.bar = match e {
                        Refused::Changed => Some(Bar::Changed),
                        Refused::Deleted => Some(Bar::Deleted),
                        Refused::Failed(_) => b.bar,
                    };
                    (format!("not saved: {}", e.say()), None)
                }
            };
            self.edit_said = Some((key, said.0, said.1));
            changed = true;
        }
        changed
    }

    /// A save's word that has had its time goes; true when the status line changes for it.
    pub fn tick_edit(&mut self) -> bool {
        let mut changed = false;
        if self.edit_said.as_ref().is_some_and(|(_, _, until)| until.is_some_and(|u| Instant::now() >= u)) {
            self.edit_said = None;
            changed = true;
        }
        if self.edit_looked.elapsed() >= LOOK {
            changed |= self.edit_look();
        }
        changed
    }

    /// The shown file on disk, looked at once a second and when the editor takes the keys: a clean buffer follows the
    /// file, an unsaved one gets the bar, a clean one whose file went goes. True when the screen changes for it.
    pub(super) fn edit_look(&mut self) -> bool {
        self.edit_looked = Instant::now();
        let Some(key) = self.edit_shown() else { return false };
        let caret = self.files().and_then(|f| f.carets.get(&key)).map_or(Pos::default(), |c| c.pos);
        let Some(b) = self.edits.get_mut(&key) else { return false };
        match b.look(caret) {
            Looked::Same => return false,
            Looked::Bar => match b.bar {
                Some(Bar::Changed) => crate::log::info("a file with unsaved edits in nerd's editor changed on disk"),
                Some(Bar::Deleted) => crate::log::info("a file with unsaved edits in nerd's editor was deleted on disk"),
                None => {}
            },
            Looked::Reloaded => {
                crate::log::info("a file shown in nerd's editor changed on disk and was read again");
                if let Some(change) = b.take_change() {
                    for sp in &mut self.spaces {
                        if let Some(c) = sp.files.carets.get_mut(&key) {
                            c.shift(change, b);
                        }
                    }
                }
            }
            Looked::Gone => {
                self.edits.remove(&key);
                crate::log::info("a file shown in nerd's editor went from disk, or is no longer text it edits");
            }
        }
        self.dirty = true;
        true
    }

    /// The bar over the text while the shown file changed or went on disk under unsaved edits: what happened and a
    /// button for each way on, drawn in the first row of `r`. Returns the rows left for the text and the buttons.
    pub(crate) fn draw_bar(&self, cells: &mut ratatui::buffer::Buffer, r: Rect, key: &Path) -> (Rect, Vec<(Rect, Action)>) {
        use ratatui::style::Style;
        let Some(bar) = self.edits.get(key).and_then(|b| b.bar).filter(|_| r.height > 2) else { return (r, Vec::new()) };
        let name = key.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (said, buttons) = match bar {
            Bar::Changed => (format!("{name} changed on disk"), [("Take from disk", Action::EditTakeDisk), ("Keep mine", Action::EditKeepMine)]),
            Bar::Deleted => (format!("{name} was deleted on disk"), [("Save again", Action::EditSaveAgain), ("Discard", Action::EditDiscard)]),
        };
        let theme = &self.theme;
        cells.set_stringn(r.x, r.y, " ".repeat(r.width as usize), r.width as usize, Style::default().bg(theme.surface));
        let (mut x, end) = (r.x, r.right());
        // the buttons come first: the sentence gives up its end so they fit
        let room = buttons.iter().map(|(l, _)| crate::slots::cells(l) + 4).sum::<usize>();
        x = cells.set_stringn(x, r.y, &said, (r.width as usize).saturating_sub(room), Style::default().fg(theme.warn).bg(theme.surface)).0;
        let mut hits = Vec::new();
        for (label, a) in buttons {
            let w = crate::slots::cells(label) as u16 + 2;
            if x + 2 + w > end {
                break;
            }
            let at = Rect::new(x + 2, r.y, w, 1);
            cells.set_stringn(at.x, at.y, format!(" {label} "), w as usize, Style::default().fg(theme.on_fill).bg(theme.fill));
            hits.push((at, a));
            x = at.right();
        }
        (Rect { y: r.y + 1, height: r.height - 1, ..r }, hits)
    }

    /// Keep mine: the file as it is on disk now becomes what the next save writes over.
    fn edit_keep_mine(&mut self) {
        let Some(key) = self.edit_shown() else { return };
        match Stamp::read(&key) {
            Ok((now, _)) => {
                if let Some(b) = self.edits.get_mut(&key) {
                    b.rebase(now);
                }
                self.edit_said = None;
                crate::log::info("unsaved edits kept over a change on disk in nerd's editor");
            }
            Err(e) => self.edit_said = Some((key, format!("not kept: {}", crate::preview::why_unreadable(&e)), None)),
        }
        self.dirty = true;
    }

    /// Save again: a file deleted on disk is written anew, in its folder, which must still be there.
    fn edit_save_again(&mut self) {
        let Some(key) = self.edit_shown() else { return };
        let Some(b) = self.edits.get_mut(&key).filter(|b| b.saving.is_none()) else { return };
        b.saving = Some(key.clone());
        b.seal();
        self.saves.ask(Save { path: key.clone(), bytes: b.bytes(), base: None, mode: b.mode, serial: b.serial() });
    }

    /// The editor's last row, `width` cells: where the caret is and whether the file is saved, and the two keys that
    /// matter, the way back kept when both do not fit; out of the keys, which line it shows.
    pub(crate) fn edit_foot(&self, key: &Path, focused: bool, width: usize) -> String {
        let Some(b) = self.edits.get(key) else { return String::new() };
        let c = self.files().and_then(|f| f.carets.get(key)).copied().unwrap_or_default();
        let said = self.edit_said.as_ref().filter(|(p, ..)| p == key).map(|(_, s, _)| s.clone());
        let state = said.unwrap_or_else(|| if b.saving.is_some() { "saving…".into() } else if b.dirty() { "unsaved".into() } else { "saved".into() });
        if !focused {
            return format!("line {} of {} · {state}", c.top + 1, b.lines.len());
        }
        let name = key.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let head = format!("{name} · line {}, col {} · {state}", c.pos.line + 1, c.pos.col + 1);
        let full = format!("{head} · Control + S saves · Escape: back to the tree");
        if crate::slots::cells(&full) <= width { full } else { format!("{head} · Escape: back to the tree") }
    }

    /// The mouse over nerd's editor: a click puts the caret there and gives it the keys, a drag selects, two clicks a
    /// word, three a line, Shift + click extends; the wheel scrolls without moving the caret. True when it took `ev`.
    pub(super) fn edit_mouse(&mut self, ev: crossterm::event::MouseEvent) -> bool {
        use crossterm::event::{MouseButton, MouseEventKind as M};
        let Some(r) = self.view.edit_rect else { return false };
        let at = ratatui::layout::Position::new(ev.column, ev.row);
        let held = self.edit_drag && matches!(ev.kind, M::Drag(_) | M::Up(_));
        if self.edit_shown().is_none() || !(r.contains(at) || held) || ev.kind == M::Down(MouseButton::Right) {
            return false;
        }
        let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
        let (x, y) = (ev.column, ev.row);
        let point = |b: &Buffer, c: &Caret| {
            c.under(b, y.saturating_sub(r.y) as usize, x.saturating_sub(r.x + crate::edit::gutter(b)) as usize)
        };
        match ev.kind {
            M::Down(MouseButton::Left) => {
                if self.focus != Focus::Edit {
                    self.edit_look();
                }
                self.focus = Focus::Edit;
                self.view.tree.clear_selection();
                self.edit_drag = true;
                if let Some(f) = self.edit_find.as_mut() {
                    f.keys = false;
                }
                let last = self.edit_click;
                let p = self.with_edit(|b, c, _| {
                    b.seal();
                    point(b, c)
                });
                let Some(p) = p else { return true };
                // a click on a line's number takes the line
                let number = self.edit_shown().and_then(|k| self.edits.get(&k)).is_some_and(|b| x < r.x + crate::edit::gutter(b));
                let n = match last {
                    _ if number => 3,
                    Some((q, when, n)) if q == p && when.elapsed() <= CLICKS => n % 3 + 1,
                    _ => 1,
                };
                self.edit_click = Some((p, Instant::now(), n));
                self.with_edit(|b, c, _| match n {
                    2 => {
                        let (s, e) = b.word(p);
                        c.anchor = Some(s);
                        c.pos = e;
                    }
                    3 => {
                        c.anchor = Some(Pos::new(p.line, 0));
                        c.pos = if p.line + 1 < b.lines.len() { Pos::new(p.line + 1, 0) } else { Pos::new(p.line, b.line_len(p.line)) };
                    }
                    _ => c.go(p, shift),
                });
            }
            M::Drag(MouseButton::Left) if self.edit_drag => {
                self.with_edit(|b, c, rows| {
                    // past the edges the view scrolls
                    if y < r.y {
                        c.scroll(b, -1, rows);
                    } else if y >= r.y + rows as u16 {
                        c.scroll(b, 1, rows);
                    }
                    let p = point(b, c);
                    c.go(p, true);
                });
            }
            M::Up(_) => self.edit_drag = false,
            M::ScrollUp | M::ScrollDown | M::ScrollLeft | M::ScrollRight => {
                let (rows, cols) = self.edit_view().map_or((0, 0), |(_, r, c)| (r, c));
                let Some(key) = self.edit_shown() else { return true };
                let wrap = self.edit_wrap(cols);
                let (Some(b), Some(c)) = (self.edits.get(&key), self.spaces.get_mut(self.active).map(|s| s.files.carets.entry(key.clone()).or_default())) else { return true };
                let sideways = matches!(ev.kind, M::ScrollLeft | M::ScrollRight) || shift;
                let back = matches!(ev.kind, M::ScrollUp | M::ScrollLeft);
                c.wrap = wrap;
                if sideways {
                    let most = if wrap.is_some() { 0 } else { crate::edit::rows::widest(b).saturating_sub(cols.saturating_sub(1)) };
                    c.left = if back { c.left.saturating_sub(4) } else { (c.left + 4).min(most) };
                } else {
                    c.scroll(b, if back { -3 } else { 3 }, rows);
                }
                self.dirty = true;
            }
            _ => {}
        }
        true
    }

    /// The menu of nerd's editor: every key it answers, as items.
    pub(super) fn edit_menu(&self, at: (u16, u16)) -> Overlay {
        use crate::menu::{Item, Menu};
        let Some(key) = self.edit_shown() else { return Overlay::None };
        let Some(b) = self.edits.get(&key) else { return Overlay::None };
        let selected = self.files().and_then(|f| f.carets.get(&key)).is_some_and(|c| c.selection().is_some());
        let mut groups = vec![
            vec![Item::new("Undo", Action::EditUndo).key("⌃+Z").enabled(b.can_undo()), Item::new("Redo", Action::EditRedo).key("⌃+Y").enabled(b.can_redo())],
            vec![
                Item::new("Cut", Action::EditCut).key("⌃+X"),
                Item::new("Copy", Action::EditCopy).key("⌃+C").enabled(selected),
                Item::new("Paste", Action::EditPaste).key("⌃+V"),
                Item::new("Select all", Action::EditSelectAll).key("⌘+A"),
            ],
            vec![
                Item::new("Find…", Action::EditFind).key("⌃+F"),
                Item::new("Replace…", Action::EditReplace).key("⌃+R"),
                Item::new("Go to line…", Action::EditGoLine).key("⌃+G"),
            ],
        ];
        groups.extend(self.find_items());
        groups.extend([
            vec![
                Item::new("Indent lines", Action::EditIndent),
                Item::new("Unindent lines", Action::EditOutdent).key("shift+tab"),
                Item::new("Comment lines", Action::EditComment).key("⌃+/"),
                Item::new("Duplicate lines", Action::EditDuplicate).key("⌃+D"),
                Item::new("Move lines up", Action::EditLinesUp).key("⌥+↑"),
                Item::new("Move lines down", Action::EditLinesDown).key("⌥+↓"),
            ],
            vec![Item::new(if self.cfg.preview_wrap { "Don't wrap long lines" } else { "Wrap long lines" }, Action::TreeWrap)],
            vec![Item::new("Save", Action::EditSave).key("⌃+S").enabled(b.dirty() && b.saving.is_none()), Item::new("Discard changes", Action::EditDiscard).enabled(b.dirty() && b.saving.is_none())],
            match b.bar {
                Some(Bar::Changed) => vec![Item::new("Take from disk", Action::EditTakeDisk), Item::new("Keep mine", Action::EditKeepMine)],
                Some(Bar::Deleted) => vec![Item::new("Save again", Action::EditSaveAgain)],
                None => Vec::new(),
            },
        ]);
        Overlay::Menu(Menu::new(super::commands::grouped(groups), at), MenuCtx::Edit)
    }

    /// An item of the editor's menu, or Save and Discard changes from the block's.
    pub(super) fn edit_act(&mut self, a: Action) {
        match a {
            Action::EditUndo => self.edit_undo(),
            Action::EditRedo => self.edit_redo(),
            Action::EditCut => self.edit_copy(true),
            Action::EditCopy => self.edit_copy(false),
            Action::EditPaste => self.edit_paste_clipboard(),
            Action::EditSelectAll => self.edit_select_all(),
            Action::EditSave => self.edit_save(),
            Action::EditDiscard | Action::EditTakeDisk => self.edit_discard(),
            Action::EditKeepMine => self.edit_keep_mine(),
            Action::EditSaveAgain => self.edit_save_again(),
            Action::EditIndent | Action::EditOutdent => {
                self.with_edit(|b, c, _| b.shift_lines(c, a == Action::EditOutdent));
            }
            Action::EditComment => self.edit_comment(),
            Action::EditDuplicate => {
                self.with_edit(|b, c, _| b.duplicate(c, false));
            }
            Action::EditLinesUp | Action::EditLinesDown => {
                self.with_edit(|b, c, _| b.move_lines(c, a == Action::EditLinesDown));
            }
            _ => self.seek_act(a),
        }
    }
}

/// A file with unsaved edits, as unsaved.json keeps it between a server and the next one on its instance.
#[derive(serde::Serialize, serde::Deserialize)]
struct Kept {
    path: PathBuf,
    lines: Vec<crate::edit::Line>,
    bom: bool,
    /// The file on disk the edits were made over.
    disk: Stamp,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Unsaved {
    files: Vec<Kept>,
}

/// Where unsaved edits wait for the next start: the person's own text, at rest on their Mac, mode 0600.
pub(crate) fn unsaved_path() -> PathBuf {
    crate::session::state_dir().join("unsaved.json")
}

/// How long the server waits for a save in flight before it ends or hands over.
const SAVES: Duration = Duration::from_secs(5);

impl App {
    /// The files with unsaved edits in nerd's editor.
    pub(crate) fn unsaved_count(&self) -> usize {
        self.edits.values().filter(|b| b.dirty()).count()
    }

    /// Before the server ends or an update execs: saves in flight end (5 s at most), then every unsaved buffer goes
    /// to unsaved.json; with none, a file left from before goes. Returns how many were kept.
    pub fn keep_unsaved(&mut self) -> usize {
        let until = Instant::now() + SAVES;
        while self.edits.values().any(|b| b.saving.is_some()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
            self.take_saves();
        }
        let path = unsaved_path();
        let files: Vec<Kept> = self.edits.values().filter(|b| b.dirty()).map(|b| Kept { path: b.path.clone(), lines: b.lines.clone(), bom: b.bom, disk: b.disk }).collect();
        let n = files.len();
        if n == 0 {
            if std::fs::remove_file(&path).is_ok() {
                crate::log::info("unsaved.json left from before removed: nothing is unsaved");
            }
            return 0;
        }
        let written = serde_json::to_vec(&Unsaved { files }).map_err(std::io::Error::other).and_then(|j| crate::paths::write_private_synced(&path, "json-tmp", &j));
        match written {
            Ok(()) => crate::log::info(&format!("unsaved edits of {n} files kept in unsaved.json for the next start")),
            Err(e) => crate::log::error(&format!("unsaved edits of {n} files could not be kept: {e}")),
        }
        n
    }

    /// The update's exec failed: the buffers are still here, so the file kept for the next build goes, or a later
    /// start would bring back text older than what was saved since.
    pub fn unkeep_unsaved(&self) {
        if std::fs::remove_file(unsaved_path()).is_ok() {
            crate::log::info("unsaved.json removed: the update did not happen and the edits stay in this server");
        }
    }

    /// At start: the edits a server before kept come back unsaved, `✎` in the tree; a file changed or gone since gets
    /// its bar, never taken as the newest text silently. The file goes once they are in.
    pub fn adopt_unsaved(&mut self) -> usize {
        let path = unsaved_path();
        let Ok(bytes) = std::fs::read(&path) else { return 0 };
        let Ok(u) = serde_json::from_slice::<Unsaved>(&bytes) else {
            // put aside, so no later stop writes over the text it may hold
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let aside = format!("unsaved.json.bad-{secs}");
            match std::fs::rename(&path, path.with_file_name(&aside)) {
                Ok(()) => crate::log::error(&format!("unsaved.json does not parse; it is kept as {aside} in the server's folder")),
                Err(e) => crate::log::error(&format!("unsaved.json does not parse and could not be put aside: {e}")),
            }
            return 0;
        };
        let mut n = 0;
        for k in u.files {
            if k.lines.last().is_none_or(|l| l.eol != crate::edit::Eol::None) {
                continue;
            }
            let bar = match Stamp::read(&k.path) {
                Ok((now, _)) if now == k.disk => None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Bar::Deleted),
                _ => Some(Bar::Changed),
            };
            let mut b = Buffer::from_lines(k.path, k.lines, k.bom, k.disk).unsaved();
            b.bar = bar;
            if !self.edits.contains_key(&b.path) {
                self.edits.insert(b.path.clone(), b);
                n += 1;
            }
        }
        let _ = std::fs::remove_file(&path);
        crate::log::info(&format!("unsaved edits of {n} files came back from unsaved.json"));
        self.dirty = true;
        n
    }

    /// The window that lists the unsaved files: before Update or Stop server (`next`), and from ≡ (none).
    pub(super) fn unsaved_overlay(&mut self, next: Option<Pending>, failed: &[String]) -> Overlay {
        let mut files: Vec<String> = self.edits.values().filter(|b| b.dirty()).map(|b| crate::paths::shown(&b.path)).collect();
        files.sort();
        let n = files.len();
        let body = if !failed.is_empty() {
            format!("Not saved: {}.", failed.join("; "))
        } else if next.is_some() {
            "Save them first, or discard them; nothing stops while you choose.".to_string()
        } else {
            "Save them, or discard them.".to_string()
        };
        let c = crate::menu::Confirm::new(format!("Unsaved files: {n}"), body)
            .rows(files.into_iter().map(|f| vec![f]).collect())
            .labels(" [Enter] save all ", " [Esc] cancel ")
            .other(" [d] discard ");
        self.dirty = true;
        Overlay::Confirm(c, Pending::Unsaved(next.map(Box::new)))
    }

    /// Save all: every unsaved file written now, then what was asked for; a file that fails keeps the window, named.
    pub(super) fn save_all(&mut self, next: Option<Box<Pending>>) {
        let mut failed = Vec::new();
        for b in self.edits.values_mut().filter(|b| b.dirty() && b.saving.is_none()) {
            let s = Save { path: b.path.clone(), bytes: b.bytes(), base: Some(b.disk), mode: b.mode, serial: b.serial() };
            match crate::edit::save(&s) {
                Ok(stamp) => b.saved_as(s.serial, stamp),
                Err(e) => {
                    if matches!(e, Refused::Changed) {
                        b.bar = Some(Bar::Changed);
                    } else if matches!(e, Refused::Deleted) {
                        b.bar = Some(Bar::Deleted);
                    }
                    failed.push(format!("{} ({})", crate::paths::shown(&b.path), e.say()));
                }
            }
        }
        crate::log::info(&format!("save all in nerd's editor: {} not saved", failed.len()));
        self.then = Some(if failed.is_empty() { self.after_unsaved(next) } else { self.unsaved_overlay(next.map(|p| *p), &failed) });
    }

    /// Discard: every unsaved edit goes, and nothing of it is kept for the next start; then what was asked for.
    pub(super) fn discard_all(&mut self, next: Option<Box<Pending>>) {
        let n = self.unsaved_count();
        self.edits.retain(|_, b| !b.dirty() || b.saving.is_some());
        crate::log::info(&format!("unsaved edits of {n} files discarded"));
        self.then = Some(self.after_unsaved(next));
    }

    /// The tree renamed `old` to `new`: a buffer of it, or of a file under it, moves with it, and every caret on it.
    pub(super) fn edits_renamed(&mut self, old: &Path, new: &Path) {
        let moved: Vec<PathBuf> = self.edits.keys().filter(|k| k.starts_with(old)).cloned().collect();
        for k in moved {
            let to = new.join(k.strip_prefix(old).unwrap_or(Path::new("")));
            let to = if to.as_os_str().is_empty() || k == old { new.to_path_buf() } else { to };
            if let Some(mut b) = self.edits.remove(&k) {
                b.path = to.clone();
                self.edits.insert(to.clone(), b);
            }
            for sp in &mut self.spaces {
                if let Some(c) = sp.files.carets.remove(&k) {
                    sp.files.carets.insert(to.clone(), c);
                }
                if let Some(EditShown { file: Ok(f), .. }) = sp.files.edit.as_mut()
                    && *f == k
                {
                    *f = to.clone();
                }
            }
            crate::log::info("a file renamed in the tree took its buffer in nerd's editor along");
        }
    }

    /// What the unsaved files' window was opened before: Update's or Stop server's own window.
    fn after_unsaved(&mut self, next: Option<Box<Pending>>) -> Overlay {
        match next.map(|p| *p) {
            Some(Pending::Update) => self.update_overlay(),
            Some(Pending::StopServer) => self.stop_overlay(),
            _ => Overlay::None,
        }
    }
}

/// What the app's tests reach of nerd's editor.
#[cfg(test)]
impl App {
    pub(super) fn caret(&self) -> Option<Caret> {
        let key = self.edit_shown()?;
        self.files()?.carets.get(&key).copied()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::config::Config;
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use std::os::unix::net::UnixStream;

    /// A 160×40 window on a folder holding `files`: one tab with pane 1, whose input comes out of the stream, and the
    /// tree open; the editor is nerd's.
    pub(in crate::app) fn edit_app(tag: &str, files: &[(&str, &str)]) -> (App, PathBuf, UnixStream) {
        use std::os::fd::IntoRawFd;
        let dir = crate::edit::tests::tmp(tag);
        for (f, body) in files {
            std::fs::write(dir.join(f), body).unwrap();
        }
        let mut app = App::new(Config::default());
        app.screen = Rect::new(0, 0, 160, 40);
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let pty = Pty::adopt(1, theirs.into_raw_fd(), None, 80, 24, app.bell.clone(), None).unwrap();
        let pane = Pane::new(1, crate::term::Term::new(80, 24, 100), pty, dir.clone(), shell_argv());
        let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, pane)]), isolation_new: None };
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
        app.next_id = 10;
        app.toggle_tree();
        (app, dir, ours)
    }

    pub(in crate::app) fn frame(app: &mut App) -> String {
        let (w, h) = (app.screen.width, app.screen.height);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        app.sync_tree();
        term.draw(|f| {
            crate::ui::frame(f, app);
        })
        .unwrap();
        let buf = term.backend().buffer().clone();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect()
    }

    pub(in crate::app) fn until(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> bool) {
        let t = Instant::now();
        while !done(app) {
            assert!(t.elapsed() < Duration::from_secs(10), "no {what}");
            std::thread::sleep(Duration::from_millis(5));
            app.take_results();
            frame(app);
        }
    }

    /// `name` selected in the tree and shown by nerd's editor.
    pub(in crate::app) fn shows(app: &mut App, dir: &Path, name: &str) {
        app.tree_mut().unwrap().select_path(&dir.join(name));
        until(app, &format!("{name} in the editor"), |a| a.edit_shown().is_some_and(|k| k.ends_with(name)) && a.view.edit_rect.is_some());
    }

    pub(in crate::app) fn key(app: &mut App, code: KeyCode, m: KeyModifiers) {
        app.key(KeyEvent::new(code, m));
    }

    pub(in crate::app) fn typed(app: &mut App, s: &str) {
        for c in s.chars() {
            let code = if matches!(c, '\r' | '\n') { KeyCode::Enter } else { KeyCode::Char(c) };
            key(app, code, KeyModifiers::NONE);
        }
    }

    pub(in crate::app) fn written(s: &mut UnixStream) -> Vec<u8> {
        use std::io::Read;
        let mut b = [0u8; 256];
        s.read(&mut b).map(|n| b[..n].to_vec()).unwrap_or_default()
    }

    /// A click in the editor's text at its row `row` (from the top shown) and column `col` of the text.
    pub(in crate::app) fn click(app: &mut App, row: u16, col: u16, m: KeyModifiers) {
        let r = app.view.edit_rect.expect("the editor is drawn");
        let gut = app.edit_shown().and_then(|k| app.edits.get(&k)).map(crate::edit::gutter).unwrap();
        let down = MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x + gut + col, row: r.y + row, modifiers: m };
        app.mouse(down, app.screen);
        app.mouse(MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), ..down }, app.screen);
    }

    pub(in crate::app) fn pencil(app: &mut App, name: &str) -> bool {
        frame(app).lines().any(|l| l.contains(&format!("{name} ✎")))
    }

    pub(in crate::app) fn saved(app: &mut App) {
        until(app, "the save", |a| a.edits.values().all(|b| b.saving.is_none()));
    }

    pub(in crate::app) fn text(app: &App) -> Vec<u8> {
        app.edit_shown().and_then(|k| app.edits.get(&k)).map(Buffer::bytes).unwrap_or_default()
    }

    fn menu_rows(o: Overlay) -> Vec<String> {
        let Overlay::Menu(m, _) = o else { panic!("a menu expected") };
        m.items.iter().filter(|i| !i.label.is_empty()).map(|i| format!("{}{}{}", if i.enabled { "" } else { "~" }, i.label, if i.key.is_empty() { String::new() } else { format!(" [{}]", i.key) })).collect()
    }

    #[test]
    fn a_click_puts_the_caret_there_typing_marks_the_file_and_control_s_writes_it() {
        let (mut app, dir, _w) = edit_app("edit-basic", &[("a.txt", "one\r\ntwo\r\n")]);
        shows(&mut app, &dir, "a.txt");
        assert_eq!(app.focus, Focus::Tree, "looking gives the editor no keys");
        click(&mut app, 1, 2, KeyModifiers::NONE);
        assert_eq!((app.focus, app.caret().map(|c| c.pos)), (Focus::Edit, Some(Pos::new(1, 2))), "the caret where the click was, with the keys");
        typed(&mut app, "X");
        assert!(pencil(&mut app, "a.txt"), "✎ beside the file");
        let s = frame(&mut app);
        assert!(s.contains("a.txt · line 2, col 4 · unsaved · Escape: back to the tree"), "{s}");
        key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        saved(&mut app);
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"one\r\ntwXo\r\n");
        assert!(!pencil(&mut app, "a.txt"), "✎ gone");
        assert!(frame(&mut app).contains("· Saved ·"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_and_the_russian_letters_are_the_chords_and_type_nothing() {
        let (mut app, dir, _w) = edit_app("edit-russian", &[("a.txt", "ab\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 2, KeyModifiers::NONE);
        typed(&mut app, "ыя");
        assert_eq!(text(&app), "abыя\n".as_bytes(), "plain Russian letters type as they are");
        key(&mut app, KeyCode::Char('я'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"ab\n", "Control + я is Control + Z");
        typed(&mut app, "ы");
        key(&mut app, KeyCode::Char('ы'), KeyModifiers::CONTROL);
        saved(&mut app);
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), "abы\n".as_bytes(), "Control + ы saves");
        key(&mut app, KeyCode::Char('с'), KeyModifiers::CONTROL);
        key(&mut app, KeyCode::Char('м'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), "abы\n".as_bytes(), "Control + с and м type nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_indents_enter_keeps_the_indent_and_undo_and_redo_walk_it() {
        let (mut app, dir, _w) = edit_app("edit-tab", &[("a.txt", "\tx\n"), ("b.txt", "y\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 9, KeyModifiers::NONE);
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        typed(&mut app, "z");
        assert_eq!(text(&app), b"\tx\n\t\tz\n", "a tab file gets tabs, and the indent carries");
        assert_eq!(app.focus, Focus::Edit, "Tab is text here, not a move");
        key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        key(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"\tx\n\t\t\n");
        shows(&mut app, &dir, "b.txt");
        click(&mut app, 0, 1, KeyModifiers::NONE);
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(text(&app), b"y    \n", "a file with no tab gets four spaces");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_file_and_back_keeps_the_unsaved_text_and_its_mark() {
        let (mut app, dir, _w) = edit_app("edit-switch", &[("a.txt", "a\n"), ("b.txt", "b\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 1, KeyModifiers::NONE);
        typed(&mut app, "!");
        shows(&mut app, &dir, "b.txt");
        assert!(pencil(&mut app, "a.txt"), "✎ stays on the file left");
        shows(&mut app, &dir, "a.txt");
        assert!(frame(&mut app).contains("a!"), "coming back finds the edit");
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"a\n", "nothing written");
        assert_eq!(app.edits.len(), 1, "the clean buffer of b is dropped once no block shows it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_clears_the_selection_then_gives_the_keys_to_the_tree_and_tab_brings_them_back() {
        let (mut app, dir, _w) = edit_app("edit-escape", &[("a.txt", "abc\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, KeyModifiers::NONE);
        key(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert!(app.caret().unwrap().selection().is_some());
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!((app.focus, app.caret().unwrap().selection()), (Focus::Edit, None));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.focus, Focus::Tree);
        assert!(!app.tree().unwrap().in_preview(), "on the rows");
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!((app.focus, app.caret().map(|c| c.pos)), (Focus::Edit, Some(Pos::new(0, 1))), "Tab from the rows: the caret where it was");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_key_or_paste_reaches_a_pane_while_the_editor_has_the_keys_and_is_not_drawn() {
        let (mut app, dir, mut pane) = edit_app("edit-leak", &[("a.txt", "a\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, KeyModifiers::NONE);
        let before = text(&app);
        let nothing = |app: &mut App, pane: &mut UnixStream, what: &str| {
            frame(app);
            typed(app, "ls\r");
            app.paste("ls\n");
            assert_eq!(app.focus, Focus::Edit, "{what}: the keys stay with the editor");
            assert_eq!(written(pane), Vec::<u8>::new(), "{what}: nothing reached the pane");
        };
        app.screen = Rect::new(0, 0, 40, 20);
        nothing(&mut app, &mut pane, "a narrow window");
        app.screen = Rect::new(0, 0, 160, 40);
        app.cfg.preview = false;
        app.files_mut().unwrap().over = false;
        app.tab_mut().unwrap().layout.toggle_zoom();
        nothing(&mut app, &mut pane, "the preview off and a pane full screen");
        app.cfg.preview = true;
        app.close_tree();
        app.focus = Focus::Edit;
        nothing(&mut app, &mut pane, "the tree hidden");
        assert!(app.edits.values().all(|b| b.bytes() == before), "and nothing went into the file unseen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_paste_keeps_its_lines_and_tabs_and_control_v_reads_the_clipboard_only_for_a_window_on_this_mac() {
        let (mut app, dir, mut pane) = edit_app("edit-paste", &[("a.txt", "\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, KeyModifiers::NONE);
        app.paste("a\tb\r\nc\rd");
        assert_eq!(text(&app), b"a\tb\nc\nd\n");
        crate::select::CLIPBOARD.with(|c| *c.borrow_mut() = Some("Z".into()));
        key(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"a\tb\nc\ndZ\n");
        app.caps.machine = Some("elsewhere".into());
        key(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert!(frame(&mut app).contains("Command + V pastes here"));
        assert_eq!(text(&app), b"a\tb\nc\ndZ\n");
        assert_eq!(written(&mut pane), Vec::<u8>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enter_and_control_click_open_the_file_with_the_keys_at_its_line() {
        let body: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        let (mut app, dir, _w) = edit_app("edit-open", &[("a.txt", &body), ("b.txt", "b\n")]);
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        frame(&mut app);
        app.focus = Focus::Tree;
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        until(&mut app, "the open", |a| a.caret().is_some() && a.files().is_some_and(|f| f.goto.is_none()));
        assert_eq!((app.focus, app.caret().unwrap().pos), (Focus::Edit, Pos::new(0, 0)), "Enter: the keys, the caret at the start");
        assert_eq!(app.next_id, 10, "no editor pane starts");
        app.focus = Focus::Panes;
        app.tree_mut().unwrap().select_path(&dir.join("b.txt"));
        let p = app.pane_mut(1).unwrap();
        p.term.feed(b"\x1b[2J\x1b[H./a.txt:30: here");
        frame(&mut app);
        let inner = app.view.hits.panes.iter().find(|h| h.id == 1).unwrap().inner;
        let down = MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: inner.x + 2, row: inner.y, modifiers: KeyModifiers::CONTROL };
        app.mouse(down, app.screen);
        until(&mut app, "the open at line 30", |a| a.files().is_some_and(|f| f.goto.is_none()) && a.caret().is_some());
        assert_eq!((app.focus, app.caret().unwrap().pos), (Focus::Edit, Pos::new(29, 0)));
        assert!(frame(&mut app).contains("line 30, col 1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tab_set_to_another_account_edits_nothing_and_says_why() {
        let (mut app, dir, _w) = edit_app("edit-account", &[("a.txt", "a\n")]);
        app.spaces[0].tabs[0].isolation_new = Some(crate::policy::Isolation { files: crate::policy::Files::Account("scout".into()), ..Default::default() });
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        until(&mut app, "the file", |a| a.tree().and_then(|t| t.shown_preview()).is_some_and(|p| p.path.ends_with("a.txt")));
        assert_eq!(app.edit_shown(), None);
        assert!(frame(&mut app).contains(super::super::editor::ACCOUNT), "the line on top says why");
        app.focus = Focus::Tree;
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        until(&mut app, "the refusal", |a| a.notice.is_some());
        assert_eq!((app.notice.as_deref(), app.focus), (Some(super::super::editor::ACCOUNT), Focus::Tree));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_only_file_shows_with_its_reason_and_takes_no_keys() {
        use std::os::unix::fs::PermissionsExt;
        let (mut app, dir, _w) = edit_app("edit-ro", &[("a.txt", "a\n")]);
        std::fs::set_permissions(dir.join("a.txt"), std::fs::Permissions::from_mode(0o444)).unwrap();
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        frame(&mut app);
        app.focus = Focus::Tree;
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        until(&mut app, "the reason", |a| frame(a).contains(crate::edit::READ_ONLY) && a.files().is_some_and(|f| f.goto.is_none()));
        assert_eq!((app.edit_shown(), app.focus), (None, Focus::Tree), "the keys go back to the tree");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_with_a_view_of_its_own_shows_the_view_until_it_is_opened_to_edit() {
        let (mut app, dir, _w) = edit_app("edit-view", &[("t.csv", "a,b\n1,2\n")]);
        app.builtins = true;
        app.tree_mut().unwrap().select_path(&dir.join("t.csv"));
        until(&mut app, "the table", |a| a.tree().and_then(|t| t.shown_preview()).is_some_and(|p| matches!(p.kind, crate::preview::Kind::Styled { .. })));
        assert_eq!(app.edit_shown(), None, "the table shows");
        app.focus = Focus::Tree;
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        until(&mut app, "the editor", |a| a.edit_shown().is_some());
        assert!(frame(&mut app).contains("1,2"), "its text, to edit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_click_on_the_text_of_a_view_opens_the_file_to_edit_and_a_drag_only_selects() {
        let (mut app, dir, _w) = edit_app("edit-view-click", &[("t.csv", "a,b\n1,2\n")]);
        app.builtins = true;
        app.tree_mut().unwrap().select_path(&dir.join("t.csv"));
        until(&mut app, "the table", |a| a.tree().and_then(|t| t.shown_preview()).is_some_and(|p| matches!(p.kind, crate::preview::Kind::Styled { .. })));
        frame(&mut app);
        let r = app.view.preview_rect.expect("the view is drawn");
        let r = Rect { y: r.y + 2, ..r };
        let at = |app: &mut App, kind, dx: u16| app.mouse(MouseEvent { kind, column: r.x + 1 + dx, row: r.y, modifiers: KeyModifiers::NONE }, app.screen);
        at(&mut app, MouseEventKind::Down(MouseButton::Left), 0);
        at(&mut app, MouseEventKind::Drag(MouseButton::Left), 2);
        at(&mut app, MouseEventKind::Up(MouseButton::Left), 2);
        assert_eq!(app.edit_shown(), None, "a drag selects the view's text");
        at(&mut app, MouseEventKind::Down(MouseButton::Right), 0);
        at(&mut app, MouseEventKind::Up(MouseButton::Right), 0);
        app.overlay = Overlay::None;
        assert_eq!(app.edit_shown(), None, "a right click opens its menu");
        at(&mut app, MouseEventKind::Down(MouseButton::Left), 0);
        at(&mut app, MouseEventKind::Up(MouseButton::Left), 0);
        until(&mut app, "the editor", |a| a.edit_shown().is_some());
        assert_eq!(app.focus, Focus::Edit, "the keys go to the text");
        frame(&mut app);
        typed(&mut app, "x");
        assert_eq!(text(&app), b"a,b\nx1,2\n", "typed at the line of the row clicked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn option_and_shift_move_select_and_delete_by_words_and_leave_the_editor_only_after_the_prefix() {
        let (mut app, dir, mut pane) = edit_app("edit-words", &[("a.txt", "one two three\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, KeyModifiers::NONE);
        key(&mut app, KeyCode::Right, KeyModifiers::ALT);
        assert_eq!(app.caret().unwrap().pos, Pos::new(0, 3));
        key(&mut app, KeyCode::Char('f'), KeyModifiers::ALT);
        assert_eq!(app.caret().unwrap().pos, Pos::new(0, 7), "as Ghostty sends Option + Right");
        key(&mut app, KeyCode::Left, KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert_eq!((app.focus, app.caret().unwrap().selection()), (Focus::Edit, Some((Pos::new(0, 4), Pos::new(0, 7)))));
        key(&mut app, KeyCode::Backspace, KeyModifiers::ALT);
        assert_eq!(text(&app), b"one  three\n");
        key(&mut app, KeyCode::Backspace, KeyModifiers::ALT);
        assert_eq!(text(&app), b" three\n", "the blanks with the word");
        key(&mut app, KeyCode::Delete, KeyModifiers::ALT);
        key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"", "Control + K at a line's end takes its break");
        key(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        key(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_ne!(app.focus, Focus::Edit, "the prefix and an arrow go to the next area");
        assert_eq!(written(&mut pane), Vec::<u8>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_moves_the_selections_lines_and_the_line_keys_reach_the_text() {
        let (mut app, dir, _w) = edit_app("edit-lines", &[("a.rs", "fn a() {\n    b\n}\n")]);
        shows(&mut app, &dir, "a.rs");
        click(&mut app, 1, 5, KeyModifiers::NONE);
        key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(text(&app), b"fn a() {\n        b\n    }\n");
        key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(text(&app), b"fn a() {\n    b\n}\n");
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.edit_click = None;
        click(&mut app, 1, 5, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('7'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"fn a() {\n    // b\n}\n", "Control + / as a terminal sends it");
        key(&mut app, KeyCode::Char('.'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"fn a() {\n    b\n}\n", "and on the Russian layout");
        key(&mut app, KeyCode::Down, KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert_eq!(text(&app), b"fn a() {\n    b\n    b\n}\n");
        key(&mut app, KeyCode::Down, KeyModifiers::ALT);
        assert_eq!(text(&app), b"fn a() {\n    b\n}\n    b\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_lines_wrap_as_the_setting_says_and_a_click_lands_on_the_row_drawn() {
        let long = format!("{}end\nlast\n", "word ".repeat(60));
        let (mut app, dir, _w) = edit_app("edit-wrap", &[("a.txt", &long)]);
        app.cfg.preview_wrap = true;
        shows(&mut app, &dir, "a.txt");
        frame(&mut app);
        click(&mut app, 1, 0, KeyModifiers::NONE);
        let c = app.caret().unwrap();
        assert!(c.pos.line == 0 && c.pos.col > 5 && c.pos.col % 5 == 0, "the second row starts at a word: {:?}", c.pos);
        key(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.caret().unwrap().pos, Pos::new(0, 0), "up by a row, not by a line");
        let s = frame(&mut app);
        assert!(s.contains("word end") && s.contains("last"), "the whole line is in view: {s}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_caret_left_past_the_end_of_a_text_that_shrank_is_brought_back_before_it_acts() {
        let (mut app, dir, _w) = edit_app("edit-stale", &[("a.rs", "one\ntwo\n")]);
        shows(&mut app, &dir, "a.rs");
        click(&mut app, 0, 0, KeyModifiers::NONE);
        let key = app.edit_shown().unwrap();
        for a in [Action::EditComment, Action::EditDuplicate, Action::EditLinesUp, Action::EditIndent, Action::EditOutdent] {
            app.spaces[0].files.carets.insert(key.clone(), Caret { anchor: Some(Pos::new(90, 7)), ..Caret::at(Pos::new(100, 3)) });
            app.run_action(a, &MenuCtx::Edit);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_shows_in_the_editor_at_once() {
        let (mut app, dir, _w) = edit_app("edit-json", &[("a.json", "{\"a\": 1}\n")]);
        app.builtins = true;
        shows(&mut app, &dir, "a.json");
        std::thread::sleep(Duration::from_millis(100));
        app.take_results();
        frame(&mut app);
        click(&mut app, 0, 1, KeyModifiers::NONE);
        typed(&mut app, " ");
        assert_eq!(text(&app), b"{ \"a\": 1}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_that_differ_from_the_last_commit_are_marked_as_they_are_typed() {
        if !crate::git::tests::git_available() {
            return;
        }
        let (mut app, _tmp, _w) = edit_app("edit-marks", &[]);
        let dir = crate::git::tests::init_repo("edit-marks").canonicalize().unwrap();
        app.spaces[0].cwd = dir.clone();
        frame(&mut app);
        shows(&mut app, &dir, "README.md");
        click(&mut app, 0, 4, KeyModifiers::NONE);
        typed(&mut app, "\nnew");
        until(&mut app, "the mark", |a| frame(a).contains("2▎new"));
        assert!(frame(&mut app).contains("1 test"), "the committed line has none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_editors_menu_names_its_keys_and_acts_like_them() {
        let (mut app, dir, _w) = edit_app("edit-menu", &[("a.txt", "abc\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "d");
        let r = app.view.edit_rect.unwrap();
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right), column: r.x + 4, row: r.y, modifiers: KeyModifiers::NONE }, app.screen);
        assert!(matches!(app.overlay, Overlay::Menu(_, MenuCtx::Edit)), "the editor's menu");
        let rows = menu_rows(std::mem::replace(&mut app.overlay, Overlay::None));
        assert_eq!(rows, ["Undo [⌃+Z]", "~Redo [⌃+Y]", "Cut [⌃+X]", "~Copy [⌃+C]", "Paste [⌃+V]", "Select all [⌘+A]", "Find… [⌃+F]", "Replace… [⌃+R]", "Go to line… [⌃+G]", "Indent lines", "Unindent lines [shift+tab]", "Comment lines [⌃+/]", "Duplicate lines [⌃+D]", "Move lines up [⌥+↑]", "Move lines down [⌥+↓]", "Wrap long lines", "Save [⌃+S]", "Discard changes"]);
        app.run_action(Action::EditDiscard, &MenuCtx::Edit);
        assert_eq!(text(&app), b"abc\n", "Discard changes");
        app.run_action(Action::EditUndo, &MenuCtx::Edit);
        assert_eq!(text(&app), b"abcd\n", "a discard undone");
        app.run_action(Action::EditSave, &MenuCtx::Edit);
        saved(&mut app);
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"abcd\n");
        let block = menu_rows(app.tree_menu(dir.join("a.txt"), false, (1, 1)));
        assert!(block.iter().any(|r| r.starts_with("~Save")) && block.iter().any(|r| r.starts_with("~Discard changes")), "the block's menu has them, greyed while saved: {block:?}");
        assert!(!block.iter().any(|r| r.starts_with("Open in new editor pane")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_selection_copies_only_on_the_key_a_double_click_takes_a_word_and_a_bare_cut_the_line() {
        let (mut app, dir, _w) = edit_app("edit-copy", &[("a.txt", "one two\nthree\n")]);
        shows(&mut app, &dir, "a.txt");
        app.to_client.clear();
        let r = app.view.edit_rect.unwrap();
        let gut = app.edit_shown().and_then(|k| app.edits.get(&k)).map(crate::edit::gutter).unwrap();
        let ev = |kind, col: u16| MouseEvent { kind, column: r.x + gut + col, row: r.y, modifiers: KeyModifiers::NONE };
        app.mouse(ev(MouseEventKind::Down(MouseButton::Left), 0), app.screen);
        app.mouse(ev(MouseEventKind::Drag(MouseButton::Left), 3), app.screen);
        app.mouse(ev(MouseEventKind::Up(MouseButton::Left), 3), app.screen);
        assert!(!String::from_utf8_lossy(&app.to_client).contains("52;c;"), "no copy on release");
        key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(String::from_utf8_lossy(&app.to_client).contains("52;c;b25l"), "one, copied");
        click(&mut app, 0, 5, KeyModifiers::NONE);
        click(&mut app, 0, 5, KeyModifiers::NONE);
        assert_eq!(app.caret().unwrap().selection(), Some((Pos::new(0, 4), Pos::new(0, 7))), "a double click takes the word");
        app.edit_click = None;
        click(&mut app, 1, 1, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"one two\n", "a cut with nothing selected takes the line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writes `bytes` to `f` with a time of change a second later than it had, as an agent's write would land.
    fn agent_writes(f: &Path, bytes: &[u8]) {
        let then = std::fs::metadata(f).map(|m| m.modified().unwrap()).unwrap_or(std::time::SystemTime::now());
        std::fs::write(f, bytes).unwrap();
        std::fs::File::options().write(true).open(f).unwrap().set_modified(then + Duration::from_secs(1)).unwrap();
    }

    fn press_bar(app: &mut App, label: &str) {
        let s = frame(app);
        let r = app.view.edit_bar.iter().map(|(r, _)| *r).find(|r| s.lines().nth(r.y as usize).is_some_and(|l| l.chars().skip(r.x as usize).take(r.width as usize).collect::<String>().contains(label))).unwrap_or_else(|| panic!("no {label} on the bar"));
        assert_eq!(app.pointer_at(app.screen, r.x, r.y), crate::pointer::POINTER, "{label} shows the hand");
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x + 1, row: r.y, modifiers: KeyModifiers::NONE }, app.screen);
    }

    #[test]
    fn a_change_on_disk_reloads_a_clean_file_and_bars_an_unsaved_one_with_take_and_keep() {
        let (mut app, dir, _w) = edit_app("edit-disk", &[("a.txt", "one\n")]);
        let f = dir.join("a.txt");
        shows(&mut app, &dir, "a.txt");
        agent_writes(&f, b"one\nagent\n");
        assert!(app.edit_look());
        assert!(frame(&mut app).contains("agent"), "a clean file follows the disk");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "!");
        agent_writes(&f, b"one\nagent again\n");
        app.edit_look();
        let s = frame(&mut app);
        assert!(s.contains("a.txt changed on disk") && s.contains("Take from disk") && s.contains("Keep mine"), "{s}");
        assert_eq!(text(&app), b"one!\nagent\n", "the unsaved text stays");
        assert!(menu_rows(app.edit_menu((1, 1))).iter().any(|r| r == "Keep mine"), "the bar's actions are in the menu");
        key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        saved(&mut app);
        assert_eq!(std::fs::read(&f).unwrap(), b"one\nagent again\n", "a save over the change is refused");
        assert!(frame(&mut app).contains("not saved: changed on disk"));
        press_bar(&mut app, "Keep mine");
        let s = frame(&mut app);
        assert!(!s.contains("a.txt changed on disk") && !s.contains("not saved"), "the bar and the refusal go: {s}");
        key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        saved(&mut app);
        assert_eq!(std::fs::read(&f).unwrap(), b"one!\nagent\n", "Keep mine: the next save writes");
        typed(&mut app, "?");
        agent_writes(&f, b"theirs\n");
        app.edit_look();
        press_bar(&mut app, "Take from disk");
        assert_eq!(text(&app), b"theirs\n");
        key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"one!?\nagent\n", "Take from disk is one step undo takes back");
        agent_writes(&f, b"narrow\n");
        app.edit_look();
        let mut cells = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 34, 4));
        let (_, hits) = app.draw_bar(&mut cells, Rect::new(0, 0, 34, 4), &f.canonicalize().unwrap());
        assert_eq!(hits.len(), 2, "in a narrow block the sentence gives way to both buttons");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_deleted_under_unsaved_edits_can_be_saved_again_and_a_clean_one_goes() {
        let (mut app, dir, _w) = edit_app("edit-deleted", &[("a.txt", "one\n"), ("b.txt", "b\n")]);
        let f = dir.join("a.txt");
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "!");
        std::fs::remove_file(&f).unwrap();
        app.edit_look();
        assert!(frame(&mut app).contains("a.txt was deleted on disk"));
        press_bar(&mut app, "Save again");
        saved(&mut app);
        assert_eq!(std::fs::read(&f).unwrap(), b"one!\n", "written anew");
        assert!(!frame(&mut app).contains("deleted on disk"));
        shows(&mut app, &dir, "b.txt");
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        app.edit_look();
        assert_eq!((app.edit_shown(), app.edits.len()), (None, 0), "a clean buffer of a file gone goes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_trees_delete_warns_of_unsaved_edits_and_its_rename_takes_them_along() {
        let (mut app, dir, _w) = edit_app("edit-tree-ops", &[("a.txt", "one\n"), ("c.txt", "c\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "!");
        app.submitted("b.txt".into(), &Ask::RenamePath(dir.join("a.txt")));
        assert!(app.edits.contains_key(&dir.join("b.txt")), "the buffer moved with its file");
        shows(&mut app, &dir, "b.txt");
        assert_eq!(text(&app), b"one!\n", "with its unsaved edit");
        let Overlay::Confirm(c, _) = app.confirm_overlay(Pending::DeletePath(dir.join("b.txt"))) else { panic!("a confirm") };
        assert!(c.body.contains("It has unsaved changes in nerd."), "{}", c.body);
        let Overlay::Confirm(c, _) = app.confirm_overlay(Pending::DeletePath(dir.join("c.txt"))) else { panic!("a confirm") };
        assert!(!c.body.contains("unsaved"));
        app.perform(Pending::DeletePath(dir.join("b.txt")));
        assert!(app.edits.is_empty() && app.unsaved_count() == 0, "confirming takes the buffer");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsaved_edits_go_to_unsaved_json_at_the_end_and_come_back_with_their_mark_and_bars() {
        crate::session::tests::with_temp_state_dir("unsaved-json", || {
            use std::os::unix::fs::PermissionsExt;
            let (mut app, dir, _w) = edit_app("edit-kept", &[("a.txt", "one\r\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
            for (name, add) in [("a.txt", "!"), ("b.txt", "?"), ("c.txt", "#")] {
                shows(&mut app, &dir, name);
                click(&mut app, 0, 0, KeyModifiers::NONE);
                typed(&mut app, add);
            }
            assert_eq!(app.keep_unsaved(), 3);
            let path = unsaved_path();
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            agent_writes(&dir.join("b.txt"), b"changed while stopped\n");
            std::fs::remove_file(dir.join("c.txt")).unwrap();
            let mut next = App::new(Config::default());
            assert_eq!(next.adopt_unsaved(), 3);
            assert!(!path.exists(), "the file goes once its edits are in");
            let a = &next.edits[&dir.join("a.txt")];
            assert_eq!((a.bytes(), a.dirty(), a.bar), (b"!one\r\n".to_vec(), true, None), "back as it was, unsaved");
            assert_eq!(next.edits[&dir.join("b.txt")].bar, Some(Bar::Changed), "never taken as the newest silently");
            assert_eq!(next.edits[&dir.join("c.txt")].bar, Some(Bar::Deleted));
            assert!(next.edit_marks().contains(&dir.join("a.txt")), "✎ in the tree");
            assert!(menu_rows(next.global_menu((1, 1))).contains(&"Unsaved files (3)…".to_string()));
            next.edits.clear();
            std::fs::write(&path, b"{\"files\": []}").unwrap();
            assert_eq!(next.keep_unsaved(), 0);
            assert!(!path.exists(), "with nothing unsaved a file left from before goes");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn the_update_path_keeps_unsaved_edits_and_a_failed_exec_takes_the_file_back() {
        crate::session::tests::with_temp_state_dir("unsaved-update", || {
            let (mut app, dir, _w) = edit_app("edit-update", &[("a.txt", "one\n")]);
            shows(&mut app, &dir, "a.txt");
            click(&mut app, 0, 0, KeyModifiers::NONE);
            typed(&mut app, "!");
            // a save in flight is waited for, so the file is never left half written
            key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
            typed(&mut app, "?");
            assert_eq!(app.keep_unsaved(), 1, "the edit made during the save is kept");
            assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"!one\n", "the save finished first");
            assert!(unsaved_path().exists());
            app.unkeep_unsaved();
            assert!(!unsaved_path().exists(), "a failed exec: the edits stay in this server, the file goes");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn take_from_disk_and_discard_keep_unsaved_edits_over_a_file_past_the_limit_and_a_save_never_cuts_it() {
        let (mut app, dir, _w) = edit_app("edit-past-limit", &[("a.txt", "one\n")]);
        let f = dir.join("a.txt");
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "!");
        let mut big = b"one\n".repeat(crate::edit::MAX as usize / 4);
        big.extend_from_slice(b"past the limit\n");
        agent_writes(&f, &big);
        app.edit_look();
        press_bar(&mut app, "Take from disk");
        assert_eq!(text(&app), b"one!\n", "the unsaved text stays");
        assert!(app.edit_said.as_ref().is_some_and(|(_, s, _)| s.starts_with("not taken from disk: too large to edit in nerd")), "and says why: {:?}", app.edit_said);
        app.run_action(Action::EditDiscard, &MenuCtx::Edit);
        assert_eq!(text(&app), b"one!\n", "Discard changes too");
        key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        saved(&mut app);
        assert!(frame(&mut app).contains("not saved: changed on disk"));
        assert_eq!(std::fs::read(&f).unwrap(), big, "the file on disk is whole");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn take_from_disk_after_the_file_went_shows_the_deleted_bar_before_any_edit_goes() {
        let (mut app, dir, _w) = edit_app("edit-take-gone", &[("a.txt", "one\n")]);
        let f = dir.join("a.txt");
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "!");
        agent_writes(&f, b"theirs\n");
        app.edit_look();
        // the file goes in the second before the next look
        std::fs::remove_file(&f).unwrap();
        press_bar(&mut app, "Take from disk");
        assert_eq!(text(&app), b"one!\n", "the unsaved text stays");
        assert!(frame(&mut app).contains("a.txt was deleted on disk"), "the bar says what happened");
        press_bar(&mut app, "Discard");
        assert_eq!((app.edit_shown(), app.unsaved_count()), (None, 0), "once seen, Discard takes it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rename_in_the_tree_while_a_save_runs_leaves_the_buffer_saved_under_its_new_name() {
        let (mut app, dir, _w) = edit_app("edit-rename-saving", &[("a.txt", "one\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "!");
        key(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        // the write lands before the rename; its answer is read only after
        std::thread::sleep(Duration::from_millis(300));
        app.submitted("b.txt".into(), &Ask::RenamePath(dir.join("a.txt")));
        saved(&mut app);
        let b = &app.edits[&dir.join("b.txt")];
        assert!(!b.dirty(), "the answer found the buffer under its new name");
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"one!\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_a_e_and_u_work_on_the_line_and_command_a_selects_all() {
        let (mut app, dir, _w) = edit_app("edit-line-keys", &[("a.txt", "one two\nthree\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 4, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!((app.caret().unwrap().pos, app.caret().unwrap().selection()), (Pos::new(0, 0), None), "Control + A: the line's start, as Command + Left in Ghostty");
        key(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(app.caret().unwrap().pos, Pos::new(0, 7), "Control + E: its end");
        key(&mut app, KeyCode::Char('ф'), KeyModifiers::CONTROL);
        assert_eq!(app.caret().unwrap().pos, Pos::new(0, 0), "on the Russian layout too");
        key(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        assert_eq!(app.caret().unwrap().selection(), Some((Pos::new(0, 0), Pos::new(0, 7))), "with Shift it selects");
        click(&mut app, 1, 3, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"one two\nee\n", "Control + U: the line up to the caret goes");
        key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(text(&app), b"one twoee\n", "at the line's start, the line break before it");
        key(&mut app, KeyCode::Char('a'), KeyModifiers::SUPER);
        assert_eq!(app.caret().unwrap().selection(), Some((Pos::new(0, 0), Pos::new(1, 0))), "Command + A selects all");
        assert!(menu_rows(app.edit_menu((1, 1))).contains(&"Select all [⌘+A]".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_arrows_and_backspace_work_as_in_a_mac_text_field() {
        let (mut app, dir, _w) = edit_app("edit-cmd-arrows", &[("a.txt", "one two\nthree\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 4, KeyModifiers::NONE);
        key(&mut app, KeyCode::Left, KeyModifiers::SUPER);
        assert_eq!(app.caret().unwrap().pos, Pos::new(0, 0), "Command + Left: the line's start");
        key(&mut app, KeyCode::Right, KeyModifiers::SUPER | KeyModifiers::SHIFT);
        assert_eq!(app.caret().unwrap().selection(), Some((Pos::new(0, 0), Pos::new(0, 7))), "Command + Shift + Right selects to the end");
        key(&mut app, KeyCode::Down, KeyModifiers::SUPER);
        assert_eq!(app.caret().unwrap().pos, Pos::new(2, 0), "Command + Down: the file's end");
        key(&mut app, KeyCode::Up, KeyModifiers::SUPER);
        assert_eq!(app.caret().unwrap().pos, Pos::new(0, 0), "Command + Up: the file's start");
        click(&mut app, 1, 3, KeyModifiers::NONE);
        key(&mut app, KeyCode::Backspace, KeyModifiers::SUPER);
        assert_eq!(text(&app), b"one two\nee\n", "Command + Backspace: the line up to the caret goes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_line_keeps_the_way_back_when_both_keys_do_not_fit() {
        let (mut app, dir, _w) = edit_app("edit-foot", &[("a.txt", "one\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, KeyModifiers::NONE);
        let key = app.edit_shown().unwrap();
        let width = app.view.edit_rect.unwrap().width as usize;
        assert!(app.edit_foot(&key, true, width).ends_with("Escape: back to the tree"), "at the default content width: {}", app.edit_foot(&key, true, width));
        assert!(frame(&mut app).contains("Escape: back to the tree"));
        assert!(app.edit_foot(&key, true, 200).contains("· Control + S saves · Escape: back to the tree"), "both where they fit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsaved_json_that_does_not_parse_is_put_aside_and_never_written_over() {
        crate::session::tests::with_temp_state_dir("unsaved-bad", || {
            let path = unsaved_path();
            std::fs::write(&path, b"{ half a file").unwrap();
            let mut app = App::new(Config::default());
            assert_eq!(app.adopt_unsaved(), 0);
            let aside: Vec<PathBuf> = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("unsaved.json.bad-")).collect();
            assert_eq!(aside.len(), 1, "put aside");
            assert!(!path.exists());
            assert_eq!(app.keep_unsaved(), 0);
            assert_eq!(std::fs::read(&aside[0]).unwrap(), b"{ half a file", "a stop with nothing unsaved leaves it");
        });
    }

    #[test]
    fn update_and_stop_ask_about_unsaved_files_first_and_save_all_names_what_it_could_not_save() {
        let (mut app, dir, _w) = edit_app("edit-e4", &[("a.txt", "one\n"), ("b.txt", "b\n")]);
        for name in ["a.txt", "b.txt"] {
            shows(&mut app, &dir, name);
            click(&mut app, 0, 0, KeyModifiers::NONE);
            typed(&mut app, "!");
        }
        app.update_available = true;
        let Overlay::Confirm(c, Pending::Unsaved(Some(next))) = app.update_overlay() else { panic!("the unsaved files first") };
        assert!(matches!(*next, Pending::Update));
        assert!(c.title.contains("Unsaved files: 2") && c.body_lines(80).iter().any(|l| l.contains("a.txt")), "{:?}", c.body_lines(80));
        agent_writes(&dir.join("b.txt"), b"agent\n");
        app.perform(Pending::Unsaved(Some(next)));
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"!one\n");
        let Some(Overlay::Confirm(c, Pending::Unsaved(_))) = app.then.take() else { panic!("the window stays") };
        assert!(c.body.contains("b.txt (changed on disk)"), "and names the file: {}", c.body);
        app.perform_other(Pending::Unsaved(Some(Box::new(Pending::StopServer))));
        assert_eq!(app.unsaved_count(), 0, "Discard drops them");
        assert!(matches!(app.then.take(), Some(Overlay::Confirm(_, Pending::StopServer))), "then Stop server's own window");
        assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"agent\n");
        assert!(matches!(app.stop_overlay(), Overlay::Confirm(_, Pending::StopServer)), "nothing unsaved: Stop asks only its own");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
