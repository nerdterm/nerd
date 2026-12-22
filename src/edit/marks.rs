//! What the text differs in from the file's last commit, for the marks beside the line numbers.

use super::Buffer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Added,
    Changed,
    /// Lines that stood right before this one are gone.
    Gone,
}

/// Differences looked for one by one.
// ceiling: a stretch with more differences is marked changed whole; the way past is a linear-space diff.
const MOST: usize = 400;

/// The marks of `new` against `old`, by line.
pub fn marks(old: &[&str], new: &[&str]) -> Vec<(usize, Mark)> {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..].iter().rev().zip(new[head..].iter().rev()).take_while(|(a, b)| a == b).count();
    let mut out = Vec::new();
    for (gone, from, to) in hunks(&old[head..old.len() - tail], &new[head..new.len() - tail]) {
        if from == to {
            // at the very end the last line there is carries it
            out.push(((head + from).min(new.len().saturating_sub(1)), Mark::Gone));
        } else {
            out.extend((head + from..head + to).map(|i| (i, if gone > 0 { Mark::Changed } else { Mark::Added })));
        }
    }
    out
}

/// The stretches where `b` differs from `a`: how many lines of `a` went, and the lines of `b` in their place.
fn hunks(a: &[&str], b: &[&str]) -> Vec<(usize, usize, usize)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n == 0 && m == 0 {
        return Vec::new();
    }
    // Myers: the furthest x on each diagonal after d differences, every round kept for the way back
    let most = MOST.min(a.len() + b.len()) as isize;
    let mid = most + 1;
    let mut v = vec![0isize; 2 * mid as usize + 1];
    let mut trace = Vec::new();
    let mut found = None;
    'out: for d in 0..=most {
        trace.push(v[(mid - d) as usize..=(mid + d) as usize].to_vec());
        for k in (-d..=d).step_by(2) {
            let i = (mid + k) as usize;
            let mut x = if k == -d || (k != d && v[i - 1] < v[i + 1]) { v[i + 1] } else { v[i - 1] + 1 };
            while x < n && x - k < m && a[x as usize] == b[(x - k) as usize] {
                x += 1;
            }
            v[i] = x;
            if x >= n && x - k >= m {
                found = Some(d);
                break 'out;
            }
        }
    }
    let Some(d) = found else { return vec![(a.len(), 0, b.len())] };
    let (mut x, mut y) = (n, m);
    let mut steps = Vec::new();
    for d in (1..=d).rev() {
        let at = |k: isize| trace[d as usize][(k + d) as usize];
        let k = x - y;
        let down = k == -d || (k != d && at(k - 1) < at(k + 1));
        let from = if down { k + 1 } else { k - 1 };
        (x, y) = (at(from), at(from) - from);
        steps.push((x as usize, y as usize, down));
    }
    let mut out: Vec<(usize, usize, usize)> = Vec::new();
    let mut end = None;
    for (x, y, down) in steps.into_iter().rev() {
        if end != Some((x, y)) {
            out.push((0, y, y));
        }
        if let Some(h) = out.last_mut() {
            if down { h.2 = y + 1 } else { h.0 += 1 }
        }
        end = Some(if down { (x, y + 1) } else { (x + 1, y) });
    }
    out
}

impl Buffer {
    /// The file as the last commit holds it (None: git does not know it); true when that is news.
    pub fn set_committed(&mut self, text: Option<String>) -> bool {
        if self.committed == text {
            return false;
        }
        self.committed = text;
        *self.marked.borrow_mut() = None;
        true
    }

    /// The marks beside the lines, against the last commit; none for a file git does not know.
    pub fn marks(&self) -> std::sync::Arc<Vec<(usize, Mark)>> {
        let serial = self.serial();
        if let Some((s, m)) = self.marked.borrow().as_ref()
            && *s == serial
        {
            return m.clone();
        }
        let made = self.committed.as_ref().map_or_else(Vec::new, |old| {
            // the buffer keeps no byte order mark; blank lines at the file's end are not counted on either side
            let old = old.trim_start_matches('\u{feff}');
            let mut old: Vec<&str> = if old.is_empty() { Vec::new() } else { old.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect() };
            let mut new: Vec<&str> = self.lines.iter().map(|l| l.text.as_str()).collect();
            for side in [&mut old, &mut new] {
                while side.last().is_some_and(|l| l.trim().is_empty()) {
                    side.pop();
                }
            }
            marks(&old, &new)
        });
        let made = std::sync::Arc::new(made);
        *self.marked.borrow_mut() = Some((serial, made.clone()));
        made
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Mark::*;

    fn of(old: &str, new: &str) -> Vec<(usize, Mark)> {
        marks(&old.split_whitespace().collect::<Vec<_>>(), &new.split_whitespace().collect::<Vec<_>>())
    }

    #[test]
    fn lines_added_changed_and_gone_are_told_apart() {
        assert_eq!(of("a b c", "a b c"), []);
        assert_eq!(of("a b c", "a x b c"), [(1, Added)]);
        assert_eq!(of("a b c", "a x c"), [(1, Changed)]);
        assert_eq!(of("a b c", "a c"), [(1, Gone)]);
        assert_eq!(of("a b c", "a b"), [(1, Gone)], "gone from the end: the last line carries it");
        assert_eq!(of("a b c d e f", "x b c d f g"), [(0, Changed), (4, Gone), (5, Added)]);
        assert_eq!(of("", "a b"), [(0, Added), (1, Added)]);
        assert_eq!(of("a", ""), [(0, Gone)]);
    }

    /// Any two texts: what is not marked is as long as the longest common part a full table finds.
    #[test]
    fn what_is_not_marked_is_the_longest_common_part() {
        let mut seed = 7u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        for _ in 0..300 {
            let mut make = || (0..next(12)).map(|_| ["a", "b", "c"][next(3) as usize]).collect::<Vec<_>>();
            let (a, b) = (make(), make());
            let mut t = vec![vec![0; b.len() + 1]; a.len() + 1];
            for i in 0..a.len() {
                for j in 0..b.len() {
                    t[i + 1][j + 1] = if a[i] == b[j] { t[i][j] + 1 } else { t[i][j + 1].max(t[i + 1][j]) };
                }
            }
            let h = hunks(&a, &b);
            let (new, gone) = (h.iter().map(|h| h.2 - h.1).sum::<usize>(), h.iter().map(|h| h.0).sum::<usize>());
            let common = t[a.len()][b.len()];
            assert_eq!((b.len() - new, a.len() - gone), (common, common), "{a:?} {b:?}");
        }
    }

    #[test]
    fn a_file_as_committed_has_no_marks_whatever_its_first_and_last_bytes() {
        for text in ["\u{feff}a,b\n1,2\n", "one\ntwo  \n", "one\r\ntwo\r\n\r\n", "", "one"] {
            let mut b = Buffer::from_bytes("/a.md".into(), text.as_bytes(), Default::default()).unwrap();
            b.set_committed(Some(text.to_string()));
            assert_eq!(*b.marks(), [], "{text:?}");
        }
        let mut b = Buffer::from_bytes("/a.md".into(), b"one\ntwo  \nthree\n", Default::default()).unwrap();
        b.set_committed(Some("one\ntwo  \n".into()));
        assert_eq!(*b.marks(), [(2, Mark::Added)], "a line after one that ends in spaces");
    }

    #[test]
    fn a_text_all_different_is_marked_whole() {
        let old: Vec<String> = (0..5000).map(|i| format!("old {i}")).collect();
        let new: Vec<String> = (0..5000).map(|i| format!("new {i}")).collect();
        let m = marks(&old.iter().map(String::as_str).collect::<Vec<_>>(), &new.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!((m.len(), m[0]), (5000, (0, Changed)));
    }
}
