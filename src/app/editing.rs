//! nerd's own editor in the file block: the file the preview shows is drawn from its buffer, a click or an explicit
//! open gives it the keys, and nothing typed or pasted while it has them reaches a pane.

use std::path::Path;

use super::*;
use crate::edit::{Buffer, Caret, Pos, Refused, Save, Stamp};

/// A save's answer from the worker: the file, the history position it wrote, and what came of it.
pub(super) type Saved = (PathBuf, usize, Result<Stamp, Refused>);

/// How long "Saved" stays on the status line.
const SAID: Duration = Duration::from_secs(2);
/// Two clicks this close are a double click.
const CLICKS: Duration = Duration::from_millis(350);

pub(super) fn save_work(jobs: Vec<Save>) -> Vec<Saved> {
    jobs.into_iter().map(|s| (s.path.clone(), s.at, crate::edit::save(&s))).collect()
}

pub(super) fn save_failed(s: &Save) -> Option<Saved> {
    Some((s.path.clone(), s.at, Err(Refused::Failed("the save failed; the log says why".into()))))
}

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
        (p.path == shown.shown && text && !view && self.edits.contains_key(key)).then(|| key.clone())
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
        self.edits.retain(|k, b| b.dirty() || b.saving || shown.contains(k));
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
                let rows = self.view.edit_rect.map_or(20, crate::edit::text_rows);
                let Some(b) = self.edits.get(&key) else { return };
                let Some(f) = self.spaces.get_mut(self.active).map(|s| &mut s.files) else { return };
                let c = f.carets.entry(key).or_default();
                if let Some(l) = line {
                    c.go(b.clamp(Pos::new(l.saturating_sub(1) as usize, 0)), false);
                    c.top = c.pos.line.saturating_sub(rows / 2);
                }
            }
            Err(_) if self.focus == Focus::Edit => self.focus = Focus::Tree,
            Err(_) => {}
        }
    }

    /// Runs `f` on the shown buffer and this block's caret on it, with the text's rows and columns, then keeps the
    /// caret in sight and every other block's caret on that buffer in its place.
    fn with_edit<R>(&mut self, f: impl FnOnce(&mut Buffer, &mut Caret, usize) -> R) -> Option<R> {
        let (key, rows, cols) = self.edit_view()?;
        let App { edits, spaces, active, .. } = self;
        let b = edits.get_mut(&key)?;
        let c = spaces.get_mut(*active)?.files.carets.entry(key.clone()).or_default();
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

    /// Puts `text` in place of the selection, or at the caret.
    fn edit_insert(&mut self, text: &str, typed: bool) {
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
        if let Some(c) = chord(&k) {
            let shift = k.modifiers.contains(KeyModifiers::SHIFT);
            match c {
                's' => self.edit_save(),
                'z' if shift => self.edit_redo(),
                'z' => self.edit_undo(),
                'y' => self.edit_redo(),
                'c' => self.edit_copy(false),
                'x' => self.edit_copy(true),
                'v' => self.edit_paste_clipboard(),
                'a' => self.edit_select_all(),
                _ => {}
            }
            return;
        }
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            KeyCode::Esc => {
                let selected = self.with_edit(|_, c, _| c.anchor.take().is_some()).unwrap_or(false);
                if !selected {
                    self.edit_leave();
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End | KeyCode::PageUp | KeyCode::PageDown => {
                self.with_edit(|b, c, rows| {
                    b.seal();
                    let sel = c.selection().filter(|_| !shift);
                    let want = c.want.unwrap_or_else(|| b.col_of(c.pos));
                    let page = rows.max(1) as isize;
                    let to = match k.code {
                        KeyCode::Left => sel.map_or_else(|| b.left(c.pos), |s| s.0),
                        KeyCode::Right => sel.map_or_else(|| b.right(c.pos), |s| s.1),
                        KeyCode::Up => b.vertical(c.pos, -1, want),
                        KeyCode::Down => b.vertical(c.pos, 1, want),
                        KeyCode::PageUp => b.vertical(c.pos, -page, want),
                        KeyCode::PageDown => b.vertical(c.pos, page, want),
                        KeyCode::Home => Pos::new(c.pos.line, 0),
                        _ => Pos::new(c.pos.line, b.line_len(c.pos.line)),
                    };
                    let vertical = matches!(k.code, KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown);
                    c.go(to, shift);
                    c.want = vertical.then_some(want);
                });
            }
            KeyCode::Enter => {
                let lead = self.with_edit(|b, c, _| b.leading(c.selection().map_or(c.pos, |s| s.0).line)).unwrap_or_default();
                self.edit_insert(&format!("\n{lead}"), false);
            }
            KeyCode::Tab => {
                let indent = self.with_edit(|b, _, _| b.indent()).unwrap_or("    ");
                self.edit_insert(indent, false);
            }
            KeyCode::Backspace | KeyCode::Delete => {
                let back = k.code == KeyCode::Backspace;
                self.with_edit(|b, c, _| {
                    let (a, z) = c.selection().unwrap_or_else(|| if back { (b.left(c.pos), c.pos) } else { (c.pos, b.right(c.pos)) });
                    let end = b.edit(a, z, "", c.pos, false);
                    c.go(end, false);
                    c.want = None;
                });
            }
            KeyCode::Char(ch) if !k.modifiers.contains(KeyModifiers::ALT) => {
                let mut tmp = [0u8; 4];
                self.edit_insert(ch.encode_utf8(&mut tmp), true);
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
        let said = if b.saving {
            "saving…"
        } else if !b.dirty() {
            "no changes to save"
        } else {
            b.saving = true;
            b.seal();
            self.saves.ask(Save { path: key.clone(), bytes: b.bytes(), base: Some(b.disk), at: b.pos() });
            return;
        };
        self.edit_said = Some((key, said.into(), Some(Instant::now() + SAID)));
        self.dirty = true;
    }

    /// Discard changes: the file as it is on disk, as one step undo can take back; a file gone from disk takes its
    /// buffer with it.
    pub(super) fn edit_discard(&mut self) {
        let Some(key) = self.edit_shown() else { return };
        match Stamp::read(&key) {
            Ok((stamp, bytes)) => {
                let done = self.with_edit(|b, c, _| b.reload(&bytes, stamp, c.pos));
                if !matches!(done, Some(Ok(()))) {
                    self.edits.remove(&key);
                }
                crate::log::info("unsaved changes discarded in nerd's editor");
            }
            Err(_) => {
                self.edits.remove(&key);
                crate::log::info("unsaved changes discarded in nerd's editor; the file is gone from disk");
            }
        }
        self.dirty = true;
    }

    /// The save worker's answers: a written file is clean at what was written, a refused one stays unsaved and says why.
    pub(super) fn take_saves(&mut self) -> bool {
        let mut changed = false;
        for (path, at, r) in self.saves.take().collect::<Vec<_>>() {
            let Some(b) = self.edits.get_mut(&path) else { continue };
            b.saving = false;
            let said = match r {
                Ok(stamp) => {
                    b.saved_as(at, stamp);
                    crate::log::info("file saved in nerd's editor");
                    ("Saved".to_string(), Some(Instant::now() + SAID))
                }
                Err(e) => {
                    crate::log::warn(&format!("save refused in nerd's editor: {}", e.say()));
                    (format!("not saved: {}", e.say()), None)
                }
            };
            self.edit_said = Some((path, said.0, said.1));
            changed = true;
        }
        changed
    }

    /// A save's word that has had its time goes; true when the status line changes for it.
    pub fn tick_edit(&mut self) -> bool {
        if self.edit_said.as_ref().is_some_and(|(_, _, until)| until.is_some_and(|u| Instant::now() >= u)) {
            self.edit_said = None;
            return true;
        }
        false
    }

    /// The editor's last row: where the caret is and whether the file is saved, and the two keys that matter; out of
    /// the keys, which line it shows.
    pub(crate) fn edit_foot(&self, key: &Path, focused: bool) -> String {
        let Some(b) = self.edits.get(key) else { return String::new() };
        let c = self.files().and_then(|f| f.carets.get(key)).copied().unwrap_or_default();
        let said = self.edit_said.as_ref().filter(|(p, ..)| p == key).map(|(_, s, _)| s.clone());
        let state = said.unwrap_or_else(|| if b.saving { "saving…".into() } else if b.dirty() { "unsaved".into() } else { "saved".into() });
        if !focused {
            return format!("line {} of {} · {state}", c.top + 1, b.lines.len());
        }
        let name = key.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        format!("{name} · line {}, col {} · {state} · Control + S saves · Escape: back to the tree", c.pos.line + 1, c.pos.col + 1)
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
            let gut = crate::edit::gutter(b);
            let row = y.saturating_sub(r.y) as usize;
            let line = (c.top + row).min(b.lines.len() - 1);
            let col = c.left + x.saturating_sub(r.x + gut) as usize;
            Pos::new(line, b.at_col(line, col))
        };
        match ev.kind {
            M::Down(MouseButton::Left) => {
                self.focus = Focus::Edit;
                self.view.tree.clear_selection();
                self.edit_drag = true;
                let last = self.edit_click;
                let p = self.with_edit(|b, c, _| {
                    b.seal();
                    point(b, c)
                });
                let Some(p) = p else { return true };
                let n = match last {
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
                        c.top = c.top.saturating_sub(1);
                    } else if y >= r.y + rows as u16 {
                        c.top = (c.top + 1).min(b.lines.len() - 1);
                    }
                    let p = point(b, c);
                    c.go(p, true);
                });
            }
            M::Up(_) => self.edit_drag = false,
            M::ScrollUp | M::ScrollDown | M::ScrollLeft | M::ScrollRight => {
                let (rows, cols) = self.edit_view().map_or((0, 0), |(_, r, c)| (r, c));
                let Some(key) = self.edit_shown() else { return true };
                let (Some(b), Some(c)) = (self.edits.get(&key), self.spaces.get_mut(self.active).map(|s| s.files.carets.entry(key.clone()).or_default())) else { return true };
                let sideways = matches!(ev.kind, M::ScrollLeft | M::ScrollRight) || shift;
                let back = matches!(ev.kind, M::ScrollUp | M::ScrollLeft);
                if sideways {
                    let widest = b.lines.iter().map(|l| crate::edit::col_of(&l.text, usize::MAX)).max().unwrap_or(0);
                    c.left = if back { c.left.saturating_sub(4) } else { (c.left + 4).min(widest.saturating_sub(cols.saturating_sub(1))) };
                } else {
                    c.top = if back { c.top.saturating_sub(3) } else { (c.top + 3).min(b.lines.len().saturating_sub(rows.max(1))) };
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
        let all = if self.cfg.prefix == crate::config::Prefix::CtrlA { "" } else { "⌃+A" };
        let items = super::commands::grouped(vec![
            vec![Item::new("Undo", Action::EditUndo).key("⌃+Z").enabled(b.can_undo()), Item::new("Redo", Action::EditRedo).key("⌃+Y").enabled(b.can_redo())],
            vec![
                Item::new("Cut", Action::EditCut).key("⌃+X"),
                Item::new("Copy", Action::EditCopy).key("⌃+C").enabled(selected),
                Item::new("Paste", Action::EditPaste).key("⌃+V"),
                Item::new("Select all", Action::EditSelectAll).key(all),
            ],
            vec![Item::new("Save", Action::EditSave).key("⌃+S").enabled(b.dirty() && !b.saving), Item::new("Discard changes", Action::EditDiscard).enabled(b.dirty() && !b.saving)],
        ]);
        Overlay::Menu(Menu::new(items, at), MenuCtx::Edit)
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
            Action::EditDiscard => self.edit_discard(),
            _ => {}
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
        let pty = Pty::adopt(1, theirs.into_raw_fd(), None, 80, 24, app.bell.clone()).unwrap();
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
        until(app, "the save", |a| a.edits.values().all(|b| !b.saving));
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
        assert!(s.contains("a.txt · line 2, col 4 · unsaved · Control + S saves"), "{s}");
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
    fn the_editors_menu_names_its_keys_and_acts_like_them() {
        let (mut app, dir, _w) = edit_app("edit-menu", &[("a.txt", "abc\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 3, KeyModifiers::NONE);
        typed(&mut app, "d");
        let r = app.view.edit_rect.unwrap();
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right), column: r.x + 4, row: r.y, modifiers: KeyModifiers::NONE }, app.screen);
        assert!(matches!(app.overlay, Overlay::Menu(_, MenuCtx::Edit)), "the editor's menu");
        let rows = menu_rows(std::mem::replace(&mut app.overlay, Overlay::None));
        assert_eq!(rows, ["Undo [⌃+Z]", "~Redo [⌃+Y]", "Cut [⌃+X]", "~Copy [⌃+C]", "Paste [⌃+V]", "Select all [⌃+A]", "Save [⌃+S]", "Discard changes"]);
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
        app.cfg.prefix = crate::config::Prefix::CtrlA;
        assert!(menu_rows(app.edit_menu((1, 1))).contains(&"Select all".to_string()), "the prefix wins Control + A");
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
}
