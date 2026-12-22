//! Lines on screen: where a long one wraps, and moves of the caret and the view by the rows drawn.

use super::{at_col, col_of, width, Buffer, Caret, Pos};

/// Where each row of `text` starts, as (character, column): one row unless lines wrap at `wrap` columns. A row ends
/// after its last space, or anywhere when it has none.
// ceiling: a line is measured again on every frame and move; the way past is keeping each line's rows until it changes.
pub fn starts(text: &str, wrap: Option<usize>) -> Vec<(usize, usize)> {
    let mut out = vec![(0, 0)];
    let Some(cols) = wrap.map(|w| w.max(1)) else { return out };
    let (mut row, mut x) = ((0, 0), 0);
    let mut space: Option<(usize, usize)> = None;
    for (i, c) in text.chars().enumerate() {
        let w = width(c, x);
        while w > 0 && x + w - row.1 > cols && i > row.0 {
            row = space.take().filter(|s| s.0 > row.0).unwrap_or((i, x));
            out.push(row);
        }
        x += w;
        if c == ' ' || c == '\t' {
            space = Some((i + 1, x));
        }
    }
    out
}

/// The row of a line, by its rows' starts, that character `ch` is on.
pub fn row_of(starts: &[(usize, usize)], ch: usize) -> usize {
    starts.partition_point(|s| s.0 <= ch).saturating_sub(1)
}

impl Caret {
    fn starts(&self, b: &Buffer, line: usize) -> Vec<(usize, usize)> {
        starts(b.lines.get(line).map_or("", |l| l.text.as_str()), self.wrap)
    }

    /// The row the caret is on, as (line, row of it), and its column there.
    fn place(&self, b: &Buffer) -> ((usize, usize), usize) {
        let s = self.starts(b, self.pos.line);
        let r = row_of(&s, self.pos.col);
        ((self.pos.line, r), b.col_of(self.pos) - s[r].1)
    }

    /// The column up and down aim for from here.
    pub fn aim(&self, b: &Buffer) -> usize {
        self.want.unwrap_or_else(|| self.place(b).1)
    }

    /// `n` rows down (or up, negative) from row `at`, stopping at the text's first and last row.
    fn walk(&self, b: &Buffer, at: (usize, usize), n: isize) -> (usize, usize) {
        let last = b.lines.len() - 1;
        if self.wrap.is_none() {
            return (at.0.saturating_add_signed(n).min(last), 0);
        }
        let mut line = at.0.min(last);
        let mut rows = self.starts(b, line).len();
        let mut row = at.1.min(rows - 1);
        for _ in 0..n.unsigned_abs() {
            if n > 0 && row + 1 < rows {
                row += 1;
            } else if n > 0 && line < last {
                line += 1;
                rows = self.starts(b, line).len();
                row = 0;
            } else if n < 0 && row > 0 {
                row -= 1;
            } else if n < 0 && line > 0 {
                line -= 1;
                rows = self.starts(b, line).len();
                row = rows - 1;
            } else {
                break;
            }
        }
        (line, row)
    }

    /// The character at column `x` of row `at`; past the row's end, its last one.
    fn at_row(&self, b: &Buffer, at: (usize, usize), x: usize) -> Pos {
        let s = self.starts(b, at.0);
        let r = at.1.min(s.len() - 1);
        let ch = at_col(b.lines.get(at.0).map_or("", |l| l.text.as_str()), s[r].1 + x);
        // the character a row ends before is drawn on the next one
        let end = s.get(r + 1).map_or(usize::MAX, |n| n.0 - 1);
        Pos::new(at.0, ch.clamp(s[r].0, end.max(s[r].0)))
    }

    /// `n` rows down (or up) at column `want`; from the last row down to the text's end, from the first up to its start.
    pub fn vertical(&self, b: &Buffer, n: isize, want: usize) -> Pos {
        let here = self.place(b).0;
        let to = self.walk(b, here, n);
        match to == here {
            true if n > 0 => b.end(),
            true => Pos::default(),
            false => self.at_row(b, to, want),
        }
    }

    /// The character drawn at row `row` and column `x` of the view.
    pub fn under(&self, b: &Buffer, row: usize, x: usize) -> Pos {
        let at = self.walk(b, (self.top, self.sub), row as isize);
        self.at_row(b, at, self.left + x)
    }

    /// Scrolls the view `n` rows, the caret staying where it is; down, no further than the last row at the bottom.
    pub fn scroll(&mut self, b: &Buffer, n: isize, rows: usize) {
        let here = (self.top, self.sub);
        let last = self.walk(b, (b.lines.len() - 1, usize::MAX), 1 - rows.max(1) as isize);
        let to = self.walk(b, here, n);
        (self.top, self.sub) = if n > 0 { to.min(last.max(here)) } else { to };
    }

    /// Scrolls so the caret is in a view of `rows` rows and `cols` columns of text.
    pub fn follow(&mut self, b: &Buffer, rows: usize, cols: usize) {
        let here = self.place(b).0;
        let first = self.walk(b, here, 1 - rows.max(1) as isize);
        (self.top, self.sub) = (self.top, self.sub).clamp(first, here);
        let x = b.col_of(self.pos);
        if x < self.left {
            self.left = x;
        } else if cols > 0 && x >= self.left + cols {
            self.left = x + 1 - cols;
        }
        // a caret that fits unscrolled shows the lines from their start: after a wider view or a reload too
        if x < cols || self.wrap.is_some() {
            self.left = 0;
        }
    }

    /// Before a jump's `follow`: a caret out of the view comes to its middle, not to its edge.
    pub fn center(&mut self, b: &Buffer, rows: usize) {
        let here = self.place(b).0;
        let top = (self.top, self.sub);
        if here < top || here > self.walk(b, top, rows.max(1) as isize - 1) {
            (self.top, self.sub) = self.walk(b, here, -(rows as isize / 2));
        }
    }
}

/// The widest line's columns: how far a sideways scroll goes.
pub fn widest(b: &Buffer) -> usize {
    b.lines.iter().map(|l| col_of(&l.text, usize::MAX)).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(s: &str) -> Buffer {
        Buffer::from_bytes("/x.txt".into(), s.as_bytes(), Default::default()).unwrap()
    }

    fn wrapped(pos: Pos, cols: usize) -> Caret {
        Caret { wrap: Some(cols), ..Caret::at(pos) }
    }

    #[test]
    fn a_long_line_wraps_after_a_space_or_anywhere_without_one() {
        assert_eq!(starts("one two three", None), [(0, 0)]);
        assert_eq!(starts("one two three", Some(8)), [(0, 0), (8, 8)]);
        assert_eq!(starts("abcdefghij", Some(4)), [(0, 0), (4, 4), (8, 8)]);
        assert_eq!(starts("ab кириллица", Some(5)), [(0, 0), (3, 3), (8, 8)]);
        assert_eq!(starts("漢字漢", Some(3)), [(0, 0), (1, 2), (2, 4)], "a wide character is never cut");
        assert_eq!(starts("\t\tx", Some(1)).len(), 3, "a width no tab fits still ends");
        assert_eq!(starts("", Some(4)), [(0, 0)]);
    }

    #[test]
    fn up_and_down_walk_the_rows_drawn_and_end_at_the_texts_ends() {
        let b = buf("one two three\nx\n");
        let mut c = wrapped(Pos::new(0, 2), 8);
        assert_eq!(c.vertical(&b, -1, 2), Pos::new(0, 0), "up from the first row: the start");
        c.pos = c.vertical(&b, 1, 2);
        assert_eq!(c.pos, Pos::new(0, 10), "the same line's second row");
        c.pos = c.vertical(&b, 1, 2);
        assert_eq!(c.pos, Pos::new(1, 1), "then the next line, no further than its end");
        c.pos = c.vertical(&b, -1, 2);
        assert_eq!(c.pos, Pos::new(0, 10));
        assert_eq!(c.vertical(&b, -5, 2), Pos::new(0, 2));
        assert_eq!(Caret::at(Pos::new(1, 1)).vertical(&buf("ab\ncd"), 1, 1), Pos::new(1, 2), "down from the last: the end");
    }

    #[test]
    fn the_view_follows_and_scrolls_by_rows() {
        let b = buf("one two three four five\nlast");
        let mut c = wrapped(Pos::new(1, 0), 6);
        c.follow(&b, 2, 7);
        assert_eq!((c.top, c.sub), (0, 4), "the row before the caret's is the view's first");
        assert_eq!(c.under(&b, 1, 2), Pos::new(1, 2), "a click on the second row");
        c.scroll(&b, -10, 2);
        assert_eq!((c.top, c.sub), (0, 0));
        assert_eq!(c.under(&b, 1, 99), Pos::new(0, 7), "past a row's end: its last character");
        c.scroll(&b, 10, 2);
        assert_eq!((c.top, c.sub), (0, 4), "no further than the last row at the bottom");
        c.pos = Pos::new(0, 0);
        c.center(&b, 2);
        assert_eq!((c.top, c.sub), (0, 0));
    }
}
