//! What a person expects a text editor to do with words, lines, indents, comments and brackets; each is one undo step.

use super::{serial, Buffer, Caret, Eol, Line, Pos, Step};

#[derive(PartialEq, Eq, Clone, Copy)]
enum Class {
    Space,
    Word,
    Mark,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Mark
    }
}

const PAIRS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];

/// Characters looked through for a bracket's pair.
// ceiling: a pair further than this is not shown, and brackets in strings and comments count; the way past is a parser.
const NEAR: usize = 100_000;

/// The most common step between the indents of neighbouring lines, in spaces.
fn step_of(lines: &[Line]) -> Option<usize> {
    let mut seen = [0usize; 9];
    let mut last = 0usize;
    for l in lines.iter().filter(|l| !l.text.trim().is_empty()).take(2000) {
        let n = l.text.len() - l.text.trim_start_matches(' ').len();
        if n > last && n - last < seen.len() {
            seen[n - last] += 1;
        }
        last = n;
    }
    // a step of one is alignment (a block comment's stars), not an indent
    (2..seen.len()).filter(|i| seen[*i] > 0).max_by_key(|i| (seen[*i], usize::MAX - i))
}

/// The lines a line action takes: the selection's, not the one it only touches at its start; else the caret's.
pub fn lines_of(c: &Caret) -> (usize, usize) {
    match c.selection() {
        Some((a, z)) if z.col == 0 && z.line > a.line => (a.line, z.line - 1),
        Some((a, z)) => (a.line, z.line),
        None => (c.pos.line, c.pos.line),
    }
}

impl Buffer {
    /// Indent: a tab when a line of the file starts with one, else the file's own step in spaces, four with none.
    pub fn indent(&self) -> String {
        let read = || if self.lines.iter().any(|l| l.text.starts_with('\t')) { "\t".into() } else { " ".repeat(step_of(&self.lines).unwrap_or(4)) };
        self.unit.get_or_init(read).clone()
    }

    fn chars(&self, line: usize) -> Vec<char> {
        self.lines.get(line).map(|l| l.text.chars().collect()).unwrap_or_default()
    }

    /// A word to the right: over blanks, then over the word or the run of marks there; from a line's end, the next line.
    pub fn word_right(&self, p: Pos) -> Pos {
        let t = self.chars(p.line);
        if p.col >= t.len() {
            return self.right(p);
        }
        let mut i = p.col;
        while i < t.len() && class(t[i]) == Class::Space {
            i += 1;
        }
        if let Some(k) = t.get(i).map(|c| class(*c)) {
            while i < t.len() && class(t[i]) == k {
                i += 1;
            }
        }
        Pos::new(p.line, i)
    }

    pub fn word_left(&self, p: Pos) -> Pos {
        if p.col == 0 {
            return self.left(p);
        }
        let t = self.chars(p.line);
        let mut i = p.col.min(t.len());
        while i > 0 && class(t[i - 1]) == Class::Space {
            i -= 1;
        }
        if let Some(k) = i.checked_sub(1).map(|j| class(t[j])) {
            while i > 0 && class(t[i - 1]) == k {
                i -= 1;
            }
        }
        Pos::new(p.line, i)
    }

    /// Home: the line's first character that is not blank, or its very start when the caret is there already.
    pub fn home(&self, p: Pos) -> Pos {
        let lead = self.leading(p.line).chars().count();
        Pos::new(p.line, if p.col == lead { 0 } else { lead })
    }

    /// What Backspace deletes back to: in a line's leading spaces a whole indent, else one character.
    pub fn back(&self, p: Pos) -> Pos {
        let unit = self.indent();
        if unit.starts_with(' ') && p.col > 1 && self.chars(p.line).iter().take(p.col).all(|c| *c == ' ') {
            return Pos::new(p.line, (p.col - 1) / unit.len() * unit.len());
        }
        self.left(p)
    }

    /// Whole lines `new` in place of `first..=last` as one undo step; the last one ends as line `last` did.
    fn put_lines(&mut self, first: usize, last: usize, new: Vec<Line>, before: Pos, after: Pos) {
        let (a, z) = (Pos::new(first, 0), Pos::new(last, self.line_len(last)));
        self.put(a, z, new, before, after);
    }

    /// `ins` in place of the text from `a` to `z`, as one undo step, each line but the last keeping its own ending.
    /// The caret was at `before` and goes to `after`.
    pub(super) fn put(&mut self, a: Pos, z: Pos, mut ins: Vec<Line>, before: Pos, after: Pos) {
        if let Some(l) = ins.last_mut() {
            l.eol = Eol::None;
        }
        self.seal();
        let removed = self.slice(a, z);
        self.splice(a, z, &ins);
        self.push(Step { id: serial(), at: a, removed, inserted: ins, before, after, bom: (self.bom, self.bom) });
    }

    /// Each line of the caret's or the selection's through `f`, which gives its new text and moves the characters
    /// from one on by so many; None leaves a line. The caret and the selection stay on their text.
    fn each_line(&mut self, c: &mut Caret, f: impl Fn(&str) -> Option<(String, usize, isize)>) {
        let (first, last) = lines_of(c);
        let (mut moved, mut new) = (Vec::new(), Vec::new());
        for l in &self.lines[first..=last] {
            let (text, from, by) = f(&l.text).unwrap_or_else(|| (l.text.clone(), 0, 0));
            moved.push((from, by));
            new.push(Line { text, eol: l.eol });
        }
        if new[..] == self.lines[first..=last] {
            return;
        }
        let shift = |p: Pos| match p.line.checked_sub(first).and_then(|i| moved.get(i)) {
            // text taken out before the caret never takes it past where it was cut
            Some(&(from, by)) if p.col >= from && (p.col > 0 || by < 0) => Pos::new(p.line, p.col.saturating_add_signed(by).max(from)),
            _ => p,
        };
        let (pos, anchor) = (shift(c.pos), c.anchor.map(shift));
        self.put_lines(first, last, new, c.pos, pos);
        (c.pos, c.anchor, c.want) = (pos, anchor, None);
    }

    /// Indents the lines of the selection, or the caret's, a step in; `out` takes a step off them.
    pub fn shift_lines(&mut self, c: &mut Caret, out: bool) {
        let unit = self.indent();
        let step = if unit == "\t" { super::TAB } else { unit.len() };
        self.each_line(c, |t| {
            if !out {
                return (!t.trim().is_empty()).then(|| (format!("{unit}{t}"), 0, unit.len() as isize));
            }
            let n = if t.starts_with('\t') { 1 } else { t.chars().take(step).take_while(|c| *c == ' ').count() };
            (n > 0).then(|| (t[n..].to_string(), 0, -(n as isize)))
        });
    }

    /// Comments the lines out, or back in when every one already is. False when nerd knows no comment for the file.
    pub fn comment(&mut self, c: &mut Caret) -> bool {
        let Some((open, close)) = comment_of(&self.path, self.lang()) else { return false };
        let (first, last) = lines_of(c);
        let full: Vec<&str> = self.lines[first..=last].iter().map(|l| l.text.as_str()).filter(|t| !t.trim().is_empty()).collect();
        // `///` and `//!` are the text of a doc comment; a line that only starts and ends with comments is not one
        let is = |t: &str| {
            let Some(rest) = t.trim().strip_prefix(open) else { return false };
            if close.is_empty() { open != "//" || !rest.starts_with(['/', '!']) } else { closes_at_end(rest, open, close) }
        };
        let lead = |t: &str| t.chars().take_while(|c| c.is_whitespace()).count();
        let (undo, at) = (!full.is_empty() && full.iter().all(|t| is(t)), full.iter().map(|t| lead(t)).min().unwrap_or(0));
        self.each_line(c, |t| {
            if t.trim().is_empty() {
                return None;
            }
            if undo {
                let n = lead(t);
                let cut = super::byte_at(t, n);
                let rest = &t[cut + open.len()..];
                let (rest, gap) = rest.strip_prefix(' ').map_or((rest, 0), |r| (r, 1));
                let rest = if close.is_empty() { rest } else { rest.trim_end().strip_suffix(close).map_or(rest, |r| r.strip_suffix(' ').unwrap_or(r)) };
                return Some((format!("{}{rest}", &t[..cut]), n, -((open.len() + gap) as isize)));
            }
            let cut = super::byte_at(t, at);
            let tail = if close.is_empty() { String::new() } else { format!(" {close}") };
            Some((format!("{}{open} {}{tail}", &t[..cut], &t[cut..]), at, open.len() as isize + 1))
        });
        true
    }

    /// The lines again under themselves; the caret goes to the copy below, or with `up` stays on the one above.
    pub fn duplicate(&mut self, c: &mut Caret, up: bool) {
        let (first, last) = lines_of(c);
        let mut new = self.lines[first..=last].to_vec();
        // the file's last line has no ending of its own: the copy above gets one
        let eol = self.eol();
        if let Some(l) = new.last_mut().filter(|l| l.eol == Eol::None) {
            l.eol = eol;
        }
        new.extend(self.lines[first..=last].iter().cloned());
        let by = if up { 0 } else { last - first + 1 };
        self.lines_go(c, (first, last), new, by as isize);
    }

    /// The lines change places with the one above or below; endings stay with their places, so a file keeps its end.
    pub fn move_lines(&mut self, c: &mut Caret, down: bool) {
        let (first, last) = lines_of(c);
        // the empty line after the last line break is the file's end, not a line to change places with
        let end = self.lines.len() - usize::from(self.lines.len() > 1 && self.lines.last().is_some_and(|l| l.text.is_empty()));
        if (down && last + 1 >= end) || (!down && (first == 0 || last >= end)) {
            return;
        }
        let (a, z) = if down { (first, last + 1) } else { (first - 1, last) };
        let mut new = self.lines[a..=z].to_vec();
        if down { new.rotate_right(1) } else { new.rotate_left(1) }
        for (l, old) in new.iter_mut().zip(&self.lines[a..=z]) {
            l.eol = old.eol;
        }
        self.lines_go(c, (a, z), new, if down { 1 } else { -1 });
    }

    /// `new` in place of lines `at`, the caret and its selection going `by` lines down with their text.
    fn lines_go(&mut self, c: &mut Caret, at: (usize, usize), new: Vec<Line>, by: isize) {
        let (lines, last) = (self.lines.len() + new.len() - (at.1 - at.0 + 1), new.last().map_or(0, |l| l.text.chars().count()));
        // an end that stood on the line after the block has no such line once the block is the text's last: the text's end
        let go = |p: Pos| match p.line.saturating_add_signed(by) {
            l if l >= lines => Pos::new(lines - 1, last),
            l => Pos::new(l, p.col),
        };
        let (pos, anchor) = (go(c.pos), c.anchor.map(go));
        self.put_lines(at.0, at.1, new, c.pos, pos);
        (c.pos, c.anchor, c.want) = (pos, anchor, None);
    }

    /// Enter: the new line keeps the indent; after an opening bracket it goes a step in, and the bracket's pair right
    /// after the caret goes to a line of its own.
    pub fn enter(&mut self, c: &mut Caret) {
        let (a, z) = c.selection().unwrap_or((c.pos, c.pos));
        let lead: String = self.leading(a.line).chars().take(a.col).collect();
        let open = self.chars(a.line).into_iter().take(a.col).fold(None, |last, c| if c.is_whitespace() { last } else { Some(c) });
        let pair = PAIRS.iter().find(|p| Some(p.0) == open);
        let closes = pair.is_some_and(|p| self.chars(z.line).get(z.col) == Some(&p.1));
        let head = format!("{lead}{}", if pair.is_some() { self.indent() } else { String::new() });
        let tail = if closes { format!("\n{lead}") } else { String::new() };
        self.edit(a, z, &format!("\n{head}{tail}"), c.pos, false);
        c.go(Pos::new(a.line + 1, head.chars().count()), false);
        c.want = None;
    }

    /// Where a typed closing bracket goes: on a line blank up to the caret it takes a step off the indent.
    pub fn close_at(&self, p: Pos, ch: char) -> Pos {
        if !PAIRS.iter().any(|q| q.1 == ch) || !self.chars(p.line).iter().take(p.col).all(|c| c.is_whitespace()) {
            return p;
        }
        Pos::new(p.line, p.col - self.indent().len().min(p.col))
    }

    /// The bracket beside the caret and its pair: the one before it first, then the one after.
    pub fn pair(&self, p: Pos) -> Option<(Pos, Pos)> {
        let text = &self.lines.get(p.line)?.text;
        p.col.checked_sub(1).into_iter().chain([p.col]).find_map(|i| {
            let c = text.chars().nth(i)?;
            let (open, close) = *PAIRS.iter().find(|q| q.0 == c || q.1 == c)?;
            let at = Pos::new(p.line, i);
            self.pair_of(at, c == open, open, close).map(|to| (at, to))
        })
    }

    fn pair_of(&self, at: Pos, forward: bool, open: char, close: char) -> Option<Pos> {
        let (mut depth, mut seen, mut line) = (0isize, 0usize, at.line);
        // true at the pair, false past the limit
        let mut step = |c: char| {
            seen += 1;
            if c == open || c == close {
                depth += if (c == open) == forward { 1 } else { -1 };
            }
            if seen > NEAR { Some(false) } else { (depth == 0).then_some(true) }
        };
        loop {
            let text = &self.lines.get(line)?.text;
            let found = if forward {
                let from = if line == at.line { at.col } else { 0 };
                text.chars().enumerate().skip(from).find_map(|(i, c)| step(c).map(|hit| (i, hit)))
            } else {
                let (part, n) = if line == at.line { (&text[..super::byte_at(text, at.col + 1)], at.col + 1) } else { (text.as_str(), text.chars().count()) };
                part.chars().rev().enumerate().find_map(|(i, c)| step(c).map(|hit| (n - 1 - i, hit)))
            };
            match found {
                Some((i, hit)) => return hit.then(|| Pos::new(line, i)),
                // an empty line counts too, so a file of them ends the search
                None if step('\n') == Some(false) => return None,
                None => line = if forward { line + 1 } else { line.checked_sub(1)? },
            }
        }
    }
}

/// Whether the comment `rest` is inside of closes at its very end, comments within it counted as nested: commenting a
/// line out leaves those in it as they are.
fn closes_at_end(rest: &str, open: &str, close: &str) -> bool {
    let (mut rest, mut depth) = (rest.as_bytes(), 1);
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(close.as_bytes()) {
            depth -= 1;
            rest = after;
            if depth == 0 {
                return rest.is_empty();
            }
        } else if let Some(after) = rest.strip_prefix(open.as_bytes()) {
            depth += 1;
            rest = after;
        } else {
            rest = &rest[1..];
        }
    }
    false
}

/// What opens and closes a comment in the file; nothing closes one that ends with its line.
fn comment_of(path: &std::path::Path, lang: crate::preview::Lang) -> Option<(&'static str, &'static str)> {
    use crate::preview::Lang;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    let name = path.file_name().and_then(|e| e.to_str()).unwrap_or_default();
    Some(match (lang, ext.as_str()) {
        (Lang::Rust | Lang::Js | Lang::Ts, _) => ("//", ""),
        (_, "c" | "h" | "cc" | "cpp" | "hpp" | "m" | "mm" | "go" | "java" | "kt" | "kts" | "swift" | "cs" | "php" | "scss" | "less" | "zig" | "dart" | "scala" | "groovy" | "jsonc" | "json5" | "proto") => ("//", ""),
        (Lang::Python | Lang::Shell | Lang::Toml | Lang::Yaml, _) => ("#", ""),
        (_, "rb" | "pl" | "r" | "conf" | "cfg" | "tf" | "nix" | "mk" | "cmake" | "ex" | "exs" | "properties") => ("#", ""),
        (_, "lua" | "sql" | "hs" | "elm") => ("--", ""),
        (_, "ini" | "el" | "clj" | "lisp" | "scm" | "asm") => (";", ""),
        (_, "css") => ("/*", "*/"),
        (Lang::Markdown, _) | (_, "html" | "htm" | "xml" | "svg" | "vue" | "plist") => ("<!--", "-->"),
        _ if matches!(name, "Makefile" | "Dockerfile" | "Gemfile" | "Rakefile" | "Brewfile" | ".gitignore" | ".dockerignore") => ("#", ""),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(name: &str, s: &str) -> Buffer {
        Buffer::from_bytes(name.into(), s.as_bytes(), Default::default()).unwrap()
    }

    fn sel(a: (usize, usize), z: (usize, usize)) -> Caret {
        Caret { pos: Pos::new(z.0, z.1), anchor: Some(Pos::new(a.0, a.1)), ..Caret::default() }
    }

    fn at(l: usize, c: usize) -> Caret {
        Caret::at(Pos::new(l, c))
    }

    fn text(b: &Buffer) -> String {
        String::from_utf8(b.bytes()).unwrap()
    }

    #[test]
    fn words_step_over_blanks_and_runs_of_marks_and_past_a_lines_end() {
        let b = buf("/a.rs", "let foo_1 = bar(); // да\nx");
        let mut p = Pos::default();
        let mut stops = Vec::new();
        for _ in 0..8 {
            p = b.word_right(p);
            stops.push((p.line, p.col));
        }
        assert_eq!(stops, [(0, 3), (0, 9), (0, 11), (0, 15), (0, 18), (0, 21), (0, 24), (1, 0)]);
        let mut back = Vec::new();
        for _ in 0..4 {
            p = b.word_left(p);
            back.push((p.line, p.col));
        }
        assert_eq!(back, [(0, 24), (0, 22), (0, 19), (0, 15)]);
    }

    #[test]
    fn the_indent_is_the_files_own() {
        assert_eq!(buf("/a.yaml", "a:\n  b:\n    c: 1\n").indent(), "  ");
        assert_eq!(buf("/a.rs", "fn a() {\n    b {\n        c\n").indent(), "    ");
        assert_eq!(buf("/a.go", "x\n\ty\n").indent(), "\t");
        assert_eq!(buf("/a.txt", "x\n").indent(), "    ");
        assert_eq!(buf("/a.js", "/**\n * a\n */\nif (a) {\n  b\n}\n").indent(), "  ", "a comment's stars are not an indent");
    }

    #[test]
    fn a_shift_of_the_selections_lines_is_one_step_and_keeps_their_endings_and_the_selection() {
        let src = "a:\r\n  b\n\nc\nend";
        let mut b = buf("/a.yaml", src);
        let mut c = sel((0, 1), (4, 0));
        b.shift_lines(&mut c, false);
        assert_eq!(text(&b), "  a:\r\n    b\n\n  c\nend", "a blank line and the line the selection only touches stay");
        assert_eq!((c.anchor, c.pos), (Some(Pos::new(0, 3)), Pos::new(4, 0)));
        b.undo();
        assert_eq!(text(&b), src, "one undo takes it all back, endings too");
        let mut c = at(1, 1);
        b.shift_lines(&mut c, true);
        assert_eq!((text(&b).as_str(), c.pos), ("a:\r\nb\n\nc\nend", Pos::new(1, 0)));
        b.shift_lines(&mut c, true);
        assert_eq!(text(&b), "a:\r\nb\n\nc\nend", "nothing left to take");
    }

    #[test]
    fn comments_go_in_at_the_least_indent_and_come_out_again() {
        let mut b = buf("/a.rs", "  a\n    b\n\n  c\n");
        let mut c = sel((0, 0), (3, 3));
        assert!(b.comment(&mut c));
        assert_eq!(text(&b), "  // a\n  //   b\n\n  // c\n");
        assert_eq!(c.pos, Pos::new(3, 6), "the caret stays on its text");
        b.comment(&mut c);
        assert_eq!(text(&b), "  a\n    b\n\n  c\n");
        let mut h = buf("/a.html", "<p>\n");
        h.comment(&mut at(0, 0));
        assert_eq!(text(&h), "<!-- <p> -->\n");
        h.comment(&mut at(0, 0));
        assert_eq!(text(&h), "<p>\n");
        assert!(!closes_at_end(&format!("{} -->", "<!--".repeat(900_000)), "<!--", "-->"), "read once, however many comments open on the line");
        // only what a comment of the whole line looks like comes back in
        for (name, line, commented) in [
            ("/a.css", "/* a */ b { } /* c */", "/* /* a */ b { } /* c */ */"),
            ("/a.css", "color: red; /* brand */", "/* color: red; /* brand */ */"),
            ("/a.html", "<p>x</p> <!-- note -->", "<!-- <p>x</p> <!-- note --> -->"),
            ("/a.html", "<!-->", "<!-- <!--> -->"),
            ("/a.rs", "/// doc", "// /// doc"),
            ("/a.rs", "//! doc", "// //! doc"),
        ] {
            let mut b = buf(name, line);
            b.comment(&mut at(0, 0));
            assert_eq!(text(&b), commented);
            // `<!-->` opens and closes with the same dashes: only undo brings it back
            if line != "<!-->" {
                b.comment(&mut at(0, 0));
                assert_eq!(text(&b), line, "and back");
            }
        }
        assert!(!buf("/a.json", "{}\n").comment(&mut at(0, 0)), "JSON has no comments");
    }

    #[test]
    fn lines_are_doubled_and_moved_and_a_missing_last_line_break_stays_missing() {
        let mut b = buf("/a.txt", "one\ntwo");
        let mut c = at(1, 2);
        b.duplicate(&mut c, false);
        assert_eq!((text(&b).as_str(), c.pos), ("one\ntwo\ntwo", Pos::new(2, 2)));
        b.undo();
        assert_eq!(text(&b), "one\ntwo");
        let mut c = at(1, 2);
        b.move_lines(&mut c, false);
        assert_eq!((text(&b).as_str(), c.pos), ("two\none", Pos::new(0, 2)));
        b.move_lines(&mut c, false);
        assert_eq!(text(&b), "two\none", "nothing above the first");
        let mut b = buf("/a.txt", "a\nb\nc\n");
        let mut c = sel((0, 0), (2, 0));
        b.move_lines(&mut c, true);
        assert_eq!((text(&b).as_str(), c.selection()), ("c\na\nb\n", Some((Pos::new(1, 0), Pos::new(3, 0)))));
        b.move_lines(&mut c, true);
        assert_eq!(text(&b), "c\na\nb\n", "the file's last line break is not a line");
        let mut b = buf("/a.txt", "a\nb\nc");
        let mut c = sel((0, 0), (2, 0));
        b.move_lines(&mut c, true);
        assert_eq!((text(&b).as_str(), c.selection()), ("c\na\nb", Some((Pos::new(1, 0), Pos::new(2, 1)))), "no line after the block: the text's end");
        b.move_lines(&mut c, false);
        assert_eq!(text(&b), "a\nb\nc", "and back");
    }

    #[test]
    fn enter_and_brackets_keep_the_shape_of_code() {
        let mut b = buf("/a.js", "if (a) {}\n  x\n");
        let mut c = at(0, 8);
        b.enter(&mut c);
        assert_eq!((text(&b).as_str(), c.pos), ("if (a) {\n  \n}\n  x\n", Pos::new(1, 2)));
        assert_eq!(b.close_at(Pos::new(1, 2), '}'), Pos::new(1, 0), "a closing bracket typed on a blank line steps out");
        assert_eq!(b.close_at(Pos::new(3, 3), '}'), Pos::new(3, 3));
        assert_eq!(b.back(Pos::new(1, 2)), Pos::new(1, 0), "Backspace takes a whole indent");
        assert_eq!(b.home(Pos::new(3, 3)), Pos::new(3, 2));
        assert_eq!(b.home(Pos::new(3, 2)), Pos::new(3, 0));
        let mut c = at(3, 3);
        b.enter(&mut c);
        assert_eq!(c.pos, Pos::new(4, 2), "the indent carries");
    }

    #[test]
    fn a_brackets_pair_is_found_over_lines_both_ways() {
        let b = buf("/a.js", "f(a, {\n  b: (1)\n})\n(");
        assert_eq!(b.pair(Pos::new(0, 1)), Some((Pos::new(0, 1), Pos::new(2, 1))));
        assert_eq!(b.pair(Pos::new(2, 1)), Some((Pos::new(2, 0), Pos::new(0, 5))), "the one before the caret first");
        assert_eq!(b.pair(Pos::new(3, 1)), None, "none to pair with");
        assert_eq!(b.pair(Pos::new(1, 3)), None);
        assert_eq!(buf("/a.js", &format!("({})", "x".repeat(NEAR))).pair(Pos::new(0, 0)), None, "too far, on one line too");
        assert_eq!(buf("/a.js", &format!("({})", "x".repeat(9))).pair(Pos::new(0, 11)), Some((Pos::new(0, 10), Pos::new(0, 0))));
    }
}
