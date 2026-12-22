//! Find, Replace and Go to line in nerd's own editor: a bar over the text that takes the keys while it is typed in.

use super::*;
use crate::edit::find::Field;
use crate::menu::Item;
use crate::edit::{Caret, Pos};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Seek {
    Find,
    Replace,
    Line,
}

/// The bar, over one file; it is not drawn over another.
pub(crate) struct Finder {
    pub(super) key: PathBuf,
    kind: Seek,
    /// What is looked for, or the line to go to.
    what: Field,
    with: Field,
    /// The keys are in the second field.
    second: bool,
    /// The keys are in the bar, not in the text.
    pub(super) keys: bool,
    case: bool,
    /// Where a search looks on from as it is typed: the caret when the bar opened, then the last match stepped to.
    from: Pos,
}

/// The matches in the text of a serial, kept until the text or what is looked for changes.
#[derive(Default)]
pub(crate) struct Hits {
    of: Option<(PathBuf, u64, String, bool)>,
    pub(crate) at: Vec<Pos>,
}

/// Columns of the bar's labels, so both fields start in one.
const LABEL: u16 = 9;
/// The narrowest a field gets before the count beside it goes.
const FIELD: u16 = 12;

impl App {
    /// The bar while it is over the file shown.
    pub(super) fn finder(&self) -> Option<&Finder> {
        let key = self.edit_shown()?;
        self.edit_find.as_ref().filter(|f| f.key == key)
    }

    /// Opens the bar, or takes the keys back to it; Find starts from the selection when it is on one line.
    pub(super) fn find_open(&mut self, kind: Seek) {
        let Some(key) = self.edit_shown() else { return };
        self.dirty = true;
        self.focus = Focus::Edit;
        let caret = self.edit_caret(&key);
        let picked = caret.selection().filter(|(a, z)| a.line == z.line && kind != Seek::Line).and_then(|(a, z)| self.edits.get(&key).map(|b| b.text(a, z)));
        let old = self.edit_find.take().filter(|f| f.kind != Seek::Line && kind != Seek::Line);
        let (what, with, case) = old.map_or_else(Default::default, |f| (f.what, f.with, f.case));
        // what was looked for already goes to Replace's second field, as there is only that left to type
        let second = kind == Seek::Replace && (picked.is_some() || !what.text.is_empty());
        let what = picked.map_or(what, Field::new);
        self.edit_find = Some(Finder { key, kind, what, with, second, keys: true, case, from: caret.selection().map_or(caret.pos, |s| s.0) });
        self.find_refresh();
    }

    fn edit_caret(&self, key: &std::path::Path) -> Caret {
        self.files().and_then(|f| f.carets.get(key)).copied().unwrap_or_default()
    }

    pub(super) fn find_close(&mut self) {
        self.edit_find = None;
        self.edit_hits = Hits::default();
        self.dirty = true;
    }

    /// The matches again, if the text or what is looked for changed since.
    pub(super) fn find_refresh(&mut self) {
        let of = self.finder().filter(|f| f.kind != Seek::Line && !f.what.text.is_empty()).and_then(|f| Some((f.key.clone(), self.edits.get(&f.key)?.serial(), f.what.text.clone(), f.case)));
        if self.edit_hits.of == of {
            return;
        }
        let at = of.as_ref().and_then(|(key, _, what, case)| Some(self.edits.get(key)?.find(what, *case))).unwrap_or_default();
        self.edit_hits = Hits { of, at };
    }

    /// What is looked for, in characters: how long each match is.
    pub(crate) fn find_len(&self) -> usize {
        self.edit_hits.of.as_ref().map_or(0, |o| o.2.chars().count())
    }

    /// The match the selection is on, by its number.
    fn find_at(&self) -> Option<usize> {
        let sel = self.edit_caret(&self.finder()?.key).selection()?;
        let i = self.edit_hits.at.binary_search(&sel.0).ok()?;
        (sel.1 == Pos::new(sel.0.line, sel.0.col + self.find_len())).then_some(i)
    }

    /// Selects match `i` and brings it into view.
    fn find_show(&mut self, i: usize) {
        let Some(&p) = self.edit_hits.at.get(i) else { return };
        let len = self.find_len();
        self.with_edit(|b, c, rows| {
            b.seal();
            c.go(p, false);
            c.go(Pos::new(p.line, p.col + len), true);
            c.want = None;
            c.center(b, rows);
        });
    }

    /// The next match, or the one before, round the text's ends.
    pub(super) fn find_step(&mut self, back: bool) {
        self.find_refresh();
        let n = self.edit_hits.at.len();
        let Some(key) = self.finder().map(|f| f.key.clone()).filter(|_| n > 0) else { return };
        let i = match self.find_at() {
            Some(i) => (i + if back { n - 1 } else { 1 }) % n,
            None => {
                let after = self.edit_hits.at.partition_point(|p| *p < self.edit_caret(&key).pos);
                (after + if back { n - 1 } else { 0 }) % n
            }
        };
        self.find_show(i);
        // typing on in the bar looks on from here
        if let (Some(f), Some(p)) = (self.edit_find.as_mut(), self.edit_hits.at.get(i)) {
            f.from = *p;
        }
    }

    /// What is looked for changed: the first match from where the search began, else the first in the text.
    fn find_typed(&mut self) {
        self.find_refresh();
        let Some(from) = self.finder().map(|f| f.from) else { return };
        let i = self.edit_hits.at.partition_point(|p| *p < from);
        if self.edit_hits.at.is_empty() {
            self.with_edit(|_, c, _| c.go(from, false));
        } else {
            self.find_show(i % self.edit_hits.at.len());
        }
    }

    /// Replace: the match selected gives way, and the next one is selected; with none selected, only that.
    pub(super) fn find_replace(&mut self) {
        self.find_refresh();
        let Some(with) = self.finder().map(|f| f.with.text.clone()) else { return };
        if self.find_at().is_some() {
            self.edit_insert(&with, false);
        }
        self.find_step(false);
    }

    pub(super) fn find_replace_all(&mut self) {
        let Some(f) = self.finder() else { return };
        let (key, what, with, case) = (f.key.clone(), f.what.text.clone(), f.with.text.clone(), f.case);
        let n = self.with_edit(|b, c, _| {
            let n = b.replace_all(&what, &with, case, c.pos);
            c.go(b.clamp(c.pos), false);
            n
        });
        self.say(key, match n.unwrap_or(Some(0)) {
            None => "nothing replaced: the result would be over 4 MiB, the most nerd edits".into(),
            Some(0) => "nothing found to replace".into(),
            Some(1) => "replaced 1 match".into(),
            Some(n) => format!("replaced {n} matches"),
        });
    }

    /// A key while the bar has them. False: the key is the editor's own (save, find, undo).
    pub(super) fn find_key(&mut self, k: KeyEvent) -> bool {
        let Some(kind) = self.finder().filter(|f| f.keys).map(|f| f.kind) else { return false };
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let Some(f) = self.edit_find.as_mut() else { return false };
        match k.code {
            KeyCode::Esc => self.find_close(),
            KeyCode::Enter if kind == Seek::Line => self.find_go(),
            KeyCode::Enter if f.second => self.find_replace(),
            KeyCode::Enter => self.find_step(shift),
            KeyCode::Down | KeyCode::Up if kind != Seek::Line => self.find_step(k.code == KeyCode::Up),
            KeyCode::Tab | KeyCode::BackTab => f.second = kind == Seek::Replace && !f.second,
            // What acts on the whole file or on the selected match; no other chord may change the text from here.
            KeyCode::Char(c) if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER) && matches!(crate::keys::latin(c), 's' | 'z' | 'y' | 'f' | 'r' | 'g' | 'c' | 'v') => return false,
            KeyCode::F(3) => return false,
            _ if f.second => {
                f.with.key(k);
            }
            _ => {
                if f.what.key(k) && kind != Seek::Line {
                    self.find_typed();
                }
            }
        }
        self.dirty = true;
        true
    }

    /// A paste into the bar's field: its first line. False while the bar has no keys.
    pub(super) fn find_paste(&mut self, s: &str) -> bool {
        if !self.finder().is_some_and(|f| f.keys) {
            return false;
        }
        let Some(f) = self.edit_find.as_mut() else { return false };
        if f.second { f.with.insert(s) } else { f.what.insert(s) }
        if !f.second && f.kind != Seek::Line {
            self.find_typed();
        }
        self.dirty = true;
        true
    }

    /// Go to line: the caret goes there and the bar goes; not a number, and the bar stays.
    fn find_go(&mut self) {
        let Some(p) = self.finder().and_then(|f| crate::edit::find::place(&f.what.text)) else { return };
        self.find_close();
        self.with_edit(|b, c, rows| {
            b.seal();
            c.go(b.clamp(p), false);
            c.want = None;
            c.center(b, rows);
        });
    }

    /// The bar's buttons as the editor's menu holds them while it is open: a narrow bar has no room for them.
    pub(super) fn find_items(&self) -> Vec<Vec<Item<Action>>> {
        let Some(f) = self.finder() else { return Vec::new() };
        let mut out = Vec::new();
        if f.kind != Seek::Line {
            out.push(vec![
                Item::new("Next match", Action::EditFindNext).key("F3"),
                Item::new("Previous match", Action::EditFindPrev).key("shift+F3"),
                Item::new(if f.case { "Ignore case" } else { "Match case" }, Action::EditFindCase),
            ]);
        }
        if f.kind == Seek::Line {
            out.push(vec![Item::new("Go to that line", Action::EditFindGo)]);
        }
        let mut last = vec![Item::new("Close the bar", Action::EditFindClose)];
        if f.kind == Seek::Replace {
            last.splice(0..0, [Item::new("Replace match", Action::EditReplaceOne), Item::new("Replace all matches", Action::EditReplaceAll)]);
        }
        out.push(last);
        out
    }

    /// A button or a field of the bar, or an item of the editor's menu.
    pub(super) fn seek_act(&mut self, a: Action) {
        match a {
            Action::EditFind => self.find_open(Seek::Find),
            Action::EditReplace => self.find_open(Seek::Replace),
            Action::EditGoLine => self.find_open(Seek::Line),
            Action::EditFindNext | Action::EditFindPrev => self.find_step(a == Action::EditFindPrev),
            Action::EditFindGo => self.find_go(),
            Action::EditFindClose => self.find_close(),
            Action::EditReplaceOne => self.find_replace(),
            Action::EditReplaceAll => self.find_replace_all(),
            Action::EditFindCase => {
                if let Some(f) = self.edit_find.as_mut() {
                    f.case = !f.case;
                    self.find_typed();
                }
            }
            Action::EditFieldWhat | Action::EditFieldWith => {
                self.focus = Focus::Edit;
                if let Some(f) = self.edit_find.as_mut() {
                    (f.keys, f.second) = (true, a == Action::EditFieldWith);
                }
            }
            _ => {}
        }
        self.dirty = true;
    }

    /// Draws the bar in the first rows of `r`: the rows left for the text, what a click on it does, and where the
    /// terminal's cursor goes while the bar has the keys.
    pub(crate) fn draw_finder(&self, cells: &mut ratatui::buffer::Buffer, r: Rect, hits: &mut Vec<(Rect, Action)>) -> (Rect, Option<(u16, u16)>) {
        use ratatui::style::{Modifier, Style};
        let Some(f) = self.finder() else { return (r, None) };
        let rows = if f.kind == Seek::Replace { 2 } else { 1 };
        if r.height < rows + 3 || r.width < LABEL + 8 {
            return (r, None);
        }
        let theme = &self.theme;
        let n = self.edit_hits.at.len();
        let count = match (f.kind, self.find_at()) {
            (Seek::Line, _) => format!("of {}", self.edits.get(&f.key).map_or(0, |b| b.lines.len())),
            _ if f.what.text.is_empty() => String::new(),
            (_, _) if n == 0 => "no match".into(),
            (_, Some(i)) => format!("{} of {n}", i + 1),
            (_, None) => format!("{n} found"),
        };
        let first: &[(&str, Action)] = match f.kind {
            Seek::Line => &[("go", Action::EditFindGo), ("×", Action::EditFindClose)],
            _ => &[("↑", Action::EditFindPrev), ("↓", Action::EditFindNext), ("Aa", Action::EditFindCase), ("×", Action::EditFindClose)],
        };
        let label = match f.kind {
            Seek::Line => "Line",
            _ => "Find",
        };
        let mut lines = vec![(label, &f.what, Action::EditFieldWhat, count, first)];
        if f.kind == Seek::Replace {
            lines.push(("Replace", &f.with, Action::EditFieldWith, String::new(), &[("replace", Action::EditReplaceOne), ("replace all", Action::EditReplaceAll)]));
        }
        let mut cursor = None;
        let bar = Style::default().bg(theme.surface);
        for (i, (label, field, act, count, buttons)) in lines.into_iter().enumerate() {
            let y = r.y + i as u16;
            cells.set_stringn(r.x, y, " ".repeat(r.width as usize), r.width as usize, bar);
            cells.set_stringn(r.x + 1, y, label, LABEL as usize - 1, bar.fg(theme.muted));
            let need = buttons.iter().map(|(l, _)| crate::slots::cells(l) as u16 + 3).sum::<u16>();
            let room = r.width - LABEL;
            // the buttons give way before the field does, the count before the buttons; the way out stays
            let close = &buttons[buttons.len() - usize::from(i == 0)..];
            let (tail, buttons) = if room >= need + FIELD { (need, buttons) } else { (4 * close.len() as u16, close) };
            let said = if count.is_empty() || room < tail + FIELD + 12 { 0 } else { 12 };
            let width = room - tail - said - u16::from(tail == 0);
            let area = Rect::new(r.x + LABEL, y, width, 1);
            let mine = f.keys && f.second == (act == Action::EditFieldWith);
            // a text longer than its field shows the part its caret is in
            let at = crate::edit::col_of(&field.text, field.at);
            let skip = at.saturating_sub(width as usize - 1);
            let shown: String = crate::render::unspoofed(&field.text).chars().skip(crate::edit::at_col(&field.text, skip)).collect();
            cells.set_stringn(area.x, y, " ".repeat(width as usize), width as usize, Style::default().bg(theme.ground));
            cells.set_stringn(area.x, y, shown.replace('\t', "    "), width as usize, Style::default().bg(theme.ground).fg(theme.text));
            hits.push((area, act));
            if mine && self.focus == Focus::Edit {
                cursor = Some((area.x + (at - skip) as u16, y));
            }
            if said > 0 {
                let none = act == Action::EditFieldWhat && n == 0 && f.kind != Seek::Line;
                cells.set_stringn(area.right() + 1, y, &count, 11, bar.fg(if none { theme.warn } else { theme.muted }));
            }
            let mut x = area.right() + said;
            for (l, a) in buttons {
                let w = crate::slots::cells(l) as u16 + 2;
                let at = Rect::new(x + 1, y, w, 1);
                let on = *a == Action::EditFindCase && f.case;
                let st = if on { Style::default().fg(theme.on_fill).bg(theme.fill).add_modifier(Modifier::BOLD) } else { bar.fg(theme.text) };
                cells.set_stringn(at.x, y, format!(" {l} "), w as usize, st);
                hits.push((at, *a));
                x = at.right();
            }
        }
        (Rect { y: r.y + rows, height: r.height - rows, ..r }, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::super::editing::tests::*;
    use super::*;
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const NONE: KeyModifiers = KeyModifiers::NONE;

    fn picked(app: &App) -> Option<(Pos, Pos)> {
        app.caret().unwrap().selection()
    }

    fn at(l: usize, a: usize, z: usize) -> Option<(Pos, Pos)> {
        Some((Pos::new(l, a), Pos::new(l, z)))
    }

    fn press(app: &mut App, a: Action) {
        frame(app);
        let r = app.view.edit_bar.iter().find(|(_, b)| *b == a).unwrap_or_else(|| panic!("no {a:?} on the bar")).0;
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x + 1, row: r.y, modifiers: NONE }, app.screen);
    }

    #[test]
    fn find_selects_as_it_is_typed_steps_round_and_gives_the_text_back() {
        let (mut app, dir, mut pane) = edit_app("find", &[("a.txt", "one\ntwo One\nthree\none\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 1, 0, NONE);
        key(&mut app, KeyCode::Char('а'), CTRL);
        typed(&mut app, "one");
        assert_eq!(picked(&app), at(1, 4, 7), "from the caret on, Control + F on the Russian layout");
        let s = frame(&mut app);
        assert!(s.contains("Find") && s.contains("2 of 3"), "{s}");
        key(&mut app, KeyCode::Enter, NONE);
        assert_eq!(picked(&app), at(3, 0, 3));
        key(&mut app, KeyCode::Enter, NONE);
        assert_eq!(picked(&app), at(0, 0, 3), "round the end");
        key(&mut app, KeyCode::Up, NONE);
        assert_eq!(picked(&app), at(3, 0, 3), "and back");
        press(&mut app, Action::EditFindCase);
        assert!(frame(&mut app).contains("of 2"), "the case counts");
        typed(&mut app, "z");
        assert!(frame(&mut app).contains("no match"));
        assert_eq!(text(&app), b"one\ntwo One\nthree\none\n", "nothing typed into the text");
        key(&mut app, KeyCode::Esc, NONE);
        assert!(!frame(&mut app).contains("no match"), "Escape closes the bar");
        typed(&mut app, "!");
        assert_eq!(text(&app), b"one\ntwo One\nthree\n!one\n", "and the keys are the text's, at the last match stepped to");
        assert_eq!(written(&mut pane), Vec::<u8>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_takes_one_and_goes_on_or_all_in_one_step() {
        let (mut app, dir, _w) = edit_app("replace", &[("a.txt", "ab ab\nab\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, NONE);
        key(&mut app, KeyCode::Char('r'), CTRL);
        typed(&mut app, "ab");
        key(&mut app, KeyCode::Tab, NONE);
        app.paste("x\nnot this");
        key(&mut app, KeyCode::Enter, NONE);
        assert_eq!((text(&app), picked(&app)), (b"x ab\nab\n".to_vec(), at(0, 2, 4)), "one, and the next is selected");
        press(&mut app, Action::EditReplaceAll);
        assert_eq!(text(&app), b"x x\nx\n");
        assert!(frame(&mut app).contains("replaced 2 matches"));
        key(&mut app, KeyCode::Char('z'), CTRL);
        assert_eq!(text(&app), b"x ab\nab\n", "one step, undone from the bar");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_chord_typed_in_the_bar_changes_the_text() {
        let (mut app, dir, _w) = edit_app("find-chords", &[("a.rs", "let x = 1;\n")]);
        shows(&mut app, &dir, "a.rs");
        click(&mut app, 0, 4, NONE);
        for what in ["x", "none"] {
            key(&mut app, KeyCode::Char('f'), CTRL);
            key(&mut app, KeyCode::Char('u'), CTRL);
            typed(&mut app, what);
            for c in "kxd/7ew".chars() {
                key(&mut app, KeyCode::Char(c), CTRL);
            }
            assert_eq!(text(&app), b"let x = 1;\n", "{what}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_narrow_bar_keeps_its_way_out_and_the_menu_has_the_rest() {
        let (mut app, dir, _w) = edit_app("find-narrow", &[("a.txt", "one\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, NONE);
        key(&mut app, KeyCode::Char('r'), CTRL);
        typed(&mut app, "one");
        let mut hits = Vec::new();
        let mut cells = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 26, 12));
        app.draw_finder(&mut cells, Rect::new(0, 0, 26, 12), &mut hits);
        let acts: Vec<Action> = hits.iter().map(|h| h.1).collect();
        assert_eq!(acts, [Action::EditFieldWhat, Action::EditFindClose, Action::EditFieldWith]);
        assert!(hits.iter().all(|h| h.0.right() <= 26), "{hits:?}");
        let labels: Vec<String> = app.find_items().into_iter().flatten().map(|i| i.label).collect();
        assert_eq!(labels, ["Next match", "Previous match", "Match case", "Replace match", "Replace all matches", "Close the bar"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn go_to_line_puts_the_caret_there_in_the_middle_of_the_view() {
        let body: String = (1..=200).map(|i| format!("line {i}\n")).collect();
        let (mut app, dir, _w) = edit_app("goto", &[("a.txt", &body)]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, NONE);
        key(&mut app, KeyCode::Char('g'), CTRL);
        assert!(frame(&mut app).contains("of 201"));
        typed(&mut app, "120:3\r");
        let c = app.caret().unwrap();
        assert_eq!(c.pos, Pos::new(119, 2));
        assert!(c.top > 90 && c.top < 115, "{}", c.top);
        assert!(frame(&mut app).contains("line 120, col 3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_click_in_the_text_takes_the_keys_from_the_bar_and_its_field_gives_them_back() {
        let (mut app, dir, _w) = edit_app("find-click", &[("a.txt", "one two\n")]);
        shows(&mut app, &dir, "a.txt");
        click(&mut app, 0, 0, NONE);
        app.run_action(Action::EditFind, &MenuCtx::Edit);
        typed(&mut app, "two");
        frame(&mut app);
        app.edit_click = None;
        click(&mut app, 0, 0, NONE);
        typed(&mut app, "!");
        assert_eq!(text(&app), b"!one two\n");
        assert!(frame(&mut app).contains("1 found"), "the bar stays");
        press(&mut app, Action::EditFieldWhat);
        typed(&mut app, "x");
        assert_eq!(text(&app), b"!one two\n");
        let r = app.view.edit_bar.iter().find(|(_, a)| *a == Action::EditFieldWhat).unwrap().0;
        assert_eq!(app.pointer_at(app.screen, r.x, r.y), crate::pointer::TEXT, "a field is text");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
