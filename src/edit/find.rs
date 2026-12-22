//! Find, Replace and Go to line: the bar's text fields and the matches in a buffer.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{Buffer, Line, Pos};

/// One line of text being typed, its caret in characters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Field {
    pub text: String,
    pub at: usize,
}

impl Field {
    pub fn new(text: String) -> Field {
        Field { at: text.chars().count(), text }
    }

    /// Text typed or pasted; a paste gives its first line.
    pub fn insert(&mut self, s: &str) {
        let line: String = s.split(['\n', '\r']).next().unwrap_or_default().chars().filter(|c| !c.is_control() || *c == '\t').collect();
        self.text.insert_str(super::byte_at(&self.text, self.at), &line);
        self.at += line.chars().count();
    }

    fn cut(&mut self, from: usize, to: usize) {
        self.text.replace_range(super::byte_at(&self.text, from)..super::byte_at(&self.text, to), "");
        self.at = from;
    }

    /// Where the word before the caret starts.
    fn word(&self) -> usize {
        let t: Vec<char> = self.text.chars().take(self.at).collect();
        let end = t.iter().rposition(|c| *c != ' ').map_or(0, |i| i + 1);
        t[..end].iter().rposition(|c| *c == ' ').map_or(0, |i| i + 1)
    }

    /// An editing key; true when the text changed.
    pub fn key(&mut self, k: KeyEvent) -> bool {
        let n = self.text.chars().count();
        let was = self.text.len();
        let line = k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Char(c) if line => match crate::keys::latin(c) {
                'u' => self.cut(0, self.at),
                'a' => self.at = 0,
                'e' => self.at = n,
                _ => {}
            },
            KeyCode::Char(c) if !alt => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace if line => self.cut(0, self.at),
            KeyCode::Backspace if alt => self.cut(self.word(), self.at),
            KeyCode::Backspace if self.at > 0 => self.cut(self.at - 1, self.at),
            KeyCode::Delete if self.at < n => self.cut(self.at, self.at + 1),
            KeyCode::Left => self.at = if line { 0 } else { self.at.saturating_sub(1) },
            KeyCode::Right => self.at = if line { n } else { (self.at + 1).min(n) },
            KeyCode::Home => self.at = 0,
            KeyCode::End => self.at = n,
            _ => {}
        }
        self.text.len() != was
    }
}

fn fold(c: char, case: bool) -> char {
    if case { c } else { c.to_lowercase().next().unwrap_or(c) }
}

/// The characters `what` starts at in `line`, none over another.
fn hits(line: &str, what: &[char], case: bool, chars: &mut Vec<char>) -> Vec<usize> {
    chars.clear();
    chars.extend(line.chars().map(|c| fold(c, case)));
    let mut out = Vec::new();
    let mut i = 0;
    while i + what.len() <= chars.len() {
        if chars[i..].starts_with(what) {
            out.push(i);
            i += what.len();
        } else {
            i += 1;
        }
    }
    out
}

impl Buffer {
    /// Where `what` starts in the text, in order; letters' case counts only with `case`. A match is on one line.
    pub fn find(&self, what: &str, case: bool) -> Vec<Pos> {
        let what: Vec<char> = what.chars().map(|c| fold(c, case)).collect();
        if what.is_empty() {
            return Vec::new();
        }
        let mut chars = Vec::new();
        self.lines.iter().enumerate().flat_map(|(i, l)| hits(&l.text, &what, case, &mut chars).into_iter().map(move |c| Pos::new(i, c))).collect()
    }

    /// Every match gives way to `with`, as one undo step; how many did. None: the text would grow past what nerd edits.
    pub fn replace_all(&mut self, what: &str, with: &str, case: bool, caret: Pos) -> Option<usize> {
        let at = self.find(what, case);
        let (Some(first), Some(last)) = (at.first().map(|p| p.line), at.last().map(|p| p.line)) else { return Some(0) };
        let grown = at.len() * with.len().saturating_sub(what.len());
        if grown > 0 && self.lines.iter().map(|l| l.text.len() + 1).sum::<usize>() + grown > super::MAX as usize {
            return None;
        }
        let len = what.chars().count();
        let mut left = at.iter().peekable();
        let new: Vec<Line> = (first..=last)
            .map(|i| {
                let l = &self.lines[i];
                let (mut text, mut from) = (String::with_capacity(l.text.len()), 0);
                let mut chars = l.text.chars();
                while let Some(p) = left.next_if(|p| p.line == i) {
                    text.extend(chars.by_ref().take(p.col - from));
                    text.push_str(with);
                    chars.by_ref().take(len).for_each(drop);
                    from = p.col + len;
                }
                text.extend(chars);
                Line { text, eol: l.eol }
            })
            .collect();
        self.put(Pos::new(first, 0), Pos::new(last, self.line_len(last)), new, caret, caret);
        Some(at.len())
    }

    /// The line a row of the file's rendered view came from: the one sharing most words with `shown`, of equals the
    /// nearest to `near` (0 the top, 1 the end).
    pub fn source_line(&self, shown: &str, near: f64) -> usize {
        let words: Vec<&str> = shown.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let want = (near * (self.lines.len() - 1) as f64) as usize;
        let score = |l: &Line| words.iter().filter(|w| l.text.contains(**w)).map(|w| w.chars().count()).sum::<usize>();
        (0..self.lines.len()).max_by_key(|i| (score(&self.lines[*i]), std::cmp::Reverse(i.abs_diff(want)))).unwrap_or(0)
    }
}

/// `120` or `120:8` as a place: the line and the character, from 1.
pub fn place(s: &str) -> Option<Pos> {
    let mut parts = s.trim().split([':', ',']).map(|p| p.trim().parse::<usize>());
    let line = parts.next()?.ok()?;
    let col = parts.next().and_then(Result::ok).unwrap_or(1);
    Some(Pos::new(line.saturating_sub(1), col.saturating_sub(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(s: &str) -> Buffer {
        Buffer::from_bytes("/a.txt".into(), s.as_bytes(), Default::default()).unwrap()
    }

    #[test]
    fn matches_ignore_case_unless_asked_and_never_overlap() {
        let b = buf("Foo foo\nКот кот\naaaa");
        assert_eq!(b.find("foo", false), [Pos::new(0, 0), Pos::new(0, 4)]);
        assert_eq!(b.find("foo", true), [Pos::new(0, 4)]);
        assert_eq!(b.find("КОТ", false), [Pos::new(1, 0), Pos::new(1, 4)]);
        assert_eq!(b.find("aa", false), [Pos::new(2, 0), Pos::new(2, 2)]);
        assert!(b.find("", false).is_empty());
    }

    #[test]
    fn replace_all_is_one_step_and_keeps_every_other_byte() {
        let src = "a x a\r\nno\nхa\nend a";
        let mut b = buf(src);
        assert_eq!(b.replace_all("a", "bb", false, Pos::default()), Some(4));
        assert_eq!(b.bytes(), "bb x bb\r\nno\nхbb\nend bb".as_bytes());
        b.undo();
        assert_eq!(b.bytes(), src.as_bytes());
        assert_eq!(b.replace_all("zz", "y", false, Pos::default()), Some(0));
        assert_eq!(b.replace_all("a", &"y".repeat(super::super::MAX as usize / 4), false, Pos::default()), None, "too large");
        assert!(!b.can_undo(), "neither leaves a step");
    }

    #[test]
    fn a_field_edits_at_its_caret_and_takes_a_pastes_first_line() {
        let mut f = Field::new("кот".into());
        let key = |f: &mut Field, c, m| f.key(KeyEvent::new(c, m));
        key(&mut f, KeyCode::Left, KeyModifiers::NONE);
        assert!(key(&mut f, KeyCode::Backspace, KeyModifiers::NONE));
        f.insert("и\nдом");
        assert_eq!((f.text.as_str(), f.at), ("кит", 2));
        key(&mut f, KeyCode::Char('г'), KeyModifiers::CONTROL);
        assert_eq!((f.text.as_str(), f.at), ("т", 0), "Control + U on the Russian layout");
        let mut f = Field::new("one two ".into());
        key(&mut f, KeyCode::Backspace, KeyModifiers::ALT);
        assert_eq!(f.text, "one ");
    }

    #[test]
    fn a_place_is_a_line_and_maybe_a_column_and_a_views_row_leads_to_its_source() {
        assert_eq!(place(" 12 "), Some(Pos::new(11, 0)));
        assert_eq!(place("12:5"), Some(Pos::new(11, 4)));
        assert_eq!(place("0"), Some(Pos::new(0, 0)));
        assert_eq!(place("x"), None);
        let b = buf("# Title\n\nSome **bold** words here\n\n- item\n- item\n");
        assert_eq!(b.source_line("Some bold words here", 0.5), 2);
        assert_eq!(b.source_line("  item", 0.9), 5, "of two alike, the nearer");
    }
}
