//! nerd's own editor: a file's text held so that saving it gives back its bytes, edits with undo, and saves that
//! check the disk first and never write over a change made there.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::preview::{Carry, Lang};

pub mod find;
pub mod marks;
pub mod ops;
pub mod rows;

/// The largest file nerd's editor takes.
pub const MAX: u64 = 4 * 1024 * 1024;
// ceiling: history keeps 10 000 steps and 64 MiB of text per buffer, the oldest dropped; the way past is history on disk.
const STEPS: usize = 10_000;
const HISTORY: usize = 64 * 1024 * 1024;
/// Characters typed on one line are one undo step until a pause this long.
const MERGE: Duration = Duration::from_secs(1);
// ceiling: a line longer than this is drawn without colours, since it would be scanned every frame; the way past is caching its runs.
pub const LONG: usize = 10_000;
/// Columns a tab advances to the next multiple of.
pub const TAB: usize = 4;

pub const TOO_LARGE: &str = "too large to edit in nerd: 4 MiB is the limit; choose nvim or vim in Settings → Editor";
pub const NOT_TEXT: &str = "not UTF-8 text";
pub const READ_ONLY: &str = "read-only file";
pub const MOVED: &str = "its folder is not where it was";

/// How a line ends; the last line of a buffer ends in `None`, which is a file with no final newline when it is not empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Eol {
    Lf,
    Crlf,
    None,
}

impl Eol {
    fn bytes(self) -> &'static [u8] {
        match self {
            Eol::Lf => b"\n",
            Eol::Crlf => b"\r\n",
            Eol::None => b"",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub text: String,
    pub eol: Eol,
}

/// What a file on disk was when nerd read or wrote it. `ctime` cannot be set back and `ino` changes when a file is
/// replaced, so a write that keeps the length and the time of change is still seen; the hash is not a security boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    hash: u64,
}

impl Stamp {
    fn of(md: &std::fs::Metadata, bytes: &[u8]) -> Stamp {
        Stamp { hash: hash(bytes), ..Stamp::meta(md) }
    }

    /// The stamp without its hash: what a stat alone tells.
    fn meta(md: &std::fs::Metadata) -> Stamp {
        Stamp { dev: md.dev(), ino: md.ino(), len: md.size(), mtime: (md.mtime(), md.mtime_nsec()), ctime: (md.ctime(), md.ctime_nsec()), hash: 0 }
    }

    /// Whether a stat of the file says it is still what this stamp saw; only a difference needs its bytes read.
    pub fn same_meta(&self, md: &std::fs::Metadata) -> bool {
        Stamp { hash: self.hash, ..Stamp::meta(md) } == *self
    }

    /// The file at `path` now, and its bytes; it must be a regular file no larger than `MAX`, else the error is
    /// `FileTooLarge`: every buffer is built or read again through here, so none ever holds part of a file.
    pub fn read(path: &Path) -> std::io::Result<(Stamp, Vec<u8>)> {
        let (dir, name) = home(path)?;
        Stamp::read_in(&dir, &name)
    }

    fn read_in(dir: &std::fs::File, name: &std::ffi::CStr) -> std::io::Result<(Stamp, Vec<u8>)> {
        let mut f = open_in(dir, name, nix::libc::O_RDONLY, 0)?;
        let md = f.metadata()?;
        if !md.is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut f).take(MAX + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX {
            return Err(std::io::Error::new(std::io::ErrorKind::FileTooLarge, TOO_LARGE));
        }
        Ok((Stamp::of(&md, &bytes), bytes))
    }
}

/// The folder of the canonical `path`, opened, and the file's name in it. Every read and write of a buffer's file goes
/// through this handle, so a link put where the folder was, or the folder moved, is refused (`MOVED`, as not found)
/// and never followed out of the project.
fn home(path: &Path) -> std::io::Result<(std::fs::File, std::ffi::CString)> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    let moved = || std::io::Error::new(std::io::ErrorKind::NotFound, MOVED);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return Err(moved()) };
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| moved())?;
    use std::os::fd::FromRawFd as _;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|_| moved())?;
    // Opened to search, not to list: a folder without its read bit holds files that can be edited.
    // SAFETY: a NUL-terminated path; the new descriptor is owned by the File.
    let fd = unsafe { nix::libc::open(c.as_ptr(), nix::libc::O_SEARCH | nix::libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let d = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut real = [0u8; nix::libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes, NUL included, into the buffer.
    if unsafe { nix::libc::fcntl(d.as_raw_fd(), nix::libc::F_GETPATH, real.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let real = std::ffi::CStr::from_bytes_until_nul(&real).map_err(|_| moved())?;
    // The data volume's own prefix names the same folder: realpath keeps it, F_GETPATH drops it for some folders.
    let bare = dir.strip_prefix("/System/Volumes/Data").ok().map(|d| Path::new("/").join(d));
    if ![Some(dir), bare.as_deref()].into_iter().flatten().any(|d| real.to_bytes() == d.as_os_str().as_bytes()) {
        return Err(moved());
    }
    Ok((d, name))
}

/// `name` in the opened folder `dir`: never through a link at the name, and never waiting on a pipe put there.
fn open_in(dir: &std::fs::File, name: &std::ffi::CStr, flags: i32, mode: u32) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    let flags = flags | nix::libc::O_CLOEXEC | nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY;
    // SAFETY: both arguments live for the call; the new descriptor is owned by the File.
    let fd = unsafe { nix::libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode as nix::libc::c_uint) };
    if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(unsafe { std::fs::File::from_raw_fd(fd) }) }
}

/// FNV-1a: the same in every build, so a stamp written to unsaved.json compares after an update.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV, |h, b| fnv(h, *b))
}

const FNV: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(h: u64, b: u8) -> u64 {
    (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
}

/// The lines of `bytes` and whether it starts with a byte order mark; refused unless it is UTF-8 with no NUL.
pub fn parse(bytes: &[u8]) -> Result<(Vec<Line>, bool), &'static str> {
    let (bom, rest) = match bytes.strip_prefix(b"\xef\xbb\xbf") {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    if rest.contains(&0) {
        return Err(NOT_TEXT);
    }
    let text = std::str::from_utf8(rest).map_err(|_| NOT_TEXT)?;
    let mut lines: Vec<Line> = Vec::new();
    let mut pieces = text.split('\n').peekable();
    while let Some(p) = pieces.next() {
        if pieces.peek().is_none() {
            lines.push(Line { text: p.into(), eol: Eol::None });
        } else if let Some(t) = p.strip_suffix('\r') {
            lines.push(Line { text: t.into(), eol: Eol::Crlf });
        } else {
            lines.push(Line { text: p.into(), eol: Eol::Lf });
        }
    }
    Ok((lines, bom))
}

/// The file's bytes for `lines`: the exact inverse of `parse`.
pub fn bytes(lines: &[Line], bom: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(lines.iter().map(|l| l.text.len() + 2).sum::<usize>() + 3);
    if bom {
        out.extend_from_slice(b"\xef\xbb\xbf");
    }
    for l in lines {
        out.extend_from_slice(l.text.as_bytes());
        out.extend_from_slice(l.eol.bytes());
    }
    out
}

/// A place in the text: a line and a character in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

impl Pos {
    pub fn new(line: usize, col: usize) -> Pos {
        Pos { line, col }
    }
}

/// Where a block's caret is in a buffer, its selection's other end, and how its view is scrolled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caret {
    pub pos: Pos,
    pub anchor: Option<Pos>,
    /// The first line drawn, the first of its rows while lines wrap, and the first column.
    pub top: usize,
    pub sub: usize,
    pub left: usize,
    /// The column up and down aim for, kept across short lines.
    pub want: Option<usize>,
    /// The columns long lines wrap at, as the view last was; None: they run past its edge.
    pub wrap: Option<usize>,
}

impl Caret {
    #[cfg(test)]
    pub fn at(pos: Pos) -> Caret {
        Caret { pos, ..Caret::default() }
    }

    /// The selection, start first; None when nothing is selected.
    pub fn selection(&self) -> Option<(Pos, Pos)> {
        self.anchor.filter(|a| *a != self.pos).map(|a| if a < self.pos { (a, self.pos) } else { (self.pos, a) })
    }

    /// Moves to `to`, extending the selection with `shift`, else dropping it.
    pub fn go(&mut self, to: Pos, shift: bool) {
        if shift {
            self.anchor.get_or_insert(self.pos);
        } else {
            self.anchor = None;
        }
        self.pos = to;
    }

    /// After `change` to its buffer elsewhere: the caret and its anchor keep their place in the text, inside it.
    pub fn shift(&mut self, change: Change, b: &Buffer) {
        self.pos = b.clamp(shifted(self.pos, change));
        self.anchor = self.anchor.map(|a| b.clamp(shifted(a, change)));
        self.top = self.top.min(b.lines.len().saturating_sub(1));
        self.sub = 0;
    }
}

/// A splice: text from `at` to `old_end` became text from `at` to `new_end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub at: Pos,
    pub old_end: Pos,
    pub new_end: Pos,
}

/// Where `p` lands after `c`: before it, unmoved; after it, moved with the text; inside what was replaced, at its start.
pub fn shifted(p: Pos, c: Change) -> Pos {
    if p <= c.at {
        p
    } else if p >= c.old_end {
        if p.line == c.old_end.line {
            Pos::new(c.new_end.line, c.new_end.col + (p.col - c.old_end.col))
        } else {
            Pos::new(p.line - c.old_end.line + c.new_end.line, p.col)
        }
    } else {
        c.at
    }
}

static SERIALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A number no text of any buffer had before.
fn serial() -> u64 {
    SERIALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// One undo step: at `at`, `removed` gave way to `inserted`; the caret was at `before` and went to `after`.
#[derive(Clone, Debug)]
struct Step {
    /// The serial of the text this step leaves.
    id: u64,
    at: Pos,
    removed: Vec<Line>,
    inserted: Vec<Line>,
    before: Pos,
    after: Pos,
    /// The byte order mark before and after: a reload may change it.
    bom: (bool, bool),
}

impl Step {
    fn size(&self) -> usize {
        self.removed.iter().chain(&self.inserted).map(|l| l.text.len() + std::mem::size_of::<Line>()).sum::<usize>() + 64
    }
}

/// A file's text as nerd's editor holds it: one per file per server, whatever shows it.
pub struct Buffer {
    /// The file, its links resolved: a save writes the file a link names and leaves the link a link.
    pub path: PathBuf,
    pub lines: Vec<Line>,
    pub bom: bool,
    /// The file as last read or written; a save writes only over that.
    pub disk: Stamp,
    lang: Lang,
    /// What is still open where each line starts, for the colours.
    carries: Vec<Carry>,
    steps: VecDeque<Step>,
    /// Steps applied, of `steps`.
    at: usize,
    /// The serial of the text before the first step kept.
    base: u64,
    /// The serial of the text the file on disk holds; None when the disk holds none of them.
    saved: Option<u64>,
    history: usize,
    /// When the last character was typed into the last step, while the next one may join it.
    typing: Option<Instant>,
    /// The last splice, for the carets of other blocks on this buffer.
    change: Option<Change>,
    /// The path a save of this buffer is writing: the tree may rename the file before the save answers.
    pub saving: Option<PathBuf>,
    /// The file changed or went on disk under unsaved edits: the bar over the text.
    pub bar: Option<Bar>,
    /// The file as last read while it differed from `disk`: the next look reads it again only once it moved on.
    checked: Option<Stamp>,
    /// The file's permission bits when it was opened, for Save again; owner-only when not known.
    pub mode: u32,
    /// Whether the text of a serial is the text `disk` holds, kept so a frame does not hash the file again.
    same: std::cell::Cell<Option<(u64, Stamp, bool)>>,
    /// The file's text in the last commit, and the marks against it of the text of a serial.
    committed: Option<String>,
    marked: std::cell::RefCell<Option<Marked>>,
    /// The file's indent, read off the text at its first use: read again later, lines just shifted would change it.
    unit: std::cell::OnceCell<String>,
}

type Marked = (u64, std::sync::Arc<Vec<(usize, marks::Mark)>>);

/// What the bar over an unsaved buffer says happened to its file on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bar {
    Changed,
    Deleted,
}

/// What a look at the disk did to a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Looked {
    /// Nothing to show.
    Same,
    /// A clean buffer took the file's new text, as one undo step.
    Reloaded,
    /// Its bar came or went.
    Bar,
    /// A clean buffer whose file went, or is no longer text nerd edits: it goes.
    Gone,
}

impl Buffer {
    /// The file at `path` for editing, or why it cannot be: too large, not UTF-8 text, or not writable.
    pub fn open(path: &Path) -> Result<Buffer, String> {
        let real = std::fs::canonicalize(path).map_err(|e| crate::preview::why_unreadable(&e))?;
        let (stamp, bytes) = Stamp::read(&real).map_err(|e| crate::preview::why_unreadable(&e))?;
        if nix::unistd::access(&real, nix::unistd::AccessFlags::W_OK).is_err() {
            return Err(READ_ONLY.into());
        }
        let mode = std::fs::metadata(&real).map_or(0o600, |m| m.mode() & 0o777);
        Buffer::from_bytes(real, &bytes, stamp).map(|b| Buffer { mode, ..b }).map_err(String::from)
    }

    /// A buffer of `bytes`, the file at `path` as `disk` saw it.
    pub fn from_bytes(path: PathBuf, bytes: &[u8], disk: Stamp) -> Result<Buffer, &'static str> {
        let (lines, bom) = parse(bytes)?;
        Ok(Buffer::from_lines(path, lines, bom, disk))
    }

    pub fn from_lines(path: PathBuf, lines: Vec<Line>, bom: bool, disk: Stamp) -> Buffer {
        let lang = crate::preview::lang_of(&path, lines.first().map_or("", |l| l.text.as_str()));
        let base = serial();
        let mut b = Buffer { path, lines, bom, disk, lang, carries: Vec::new(), steps: VecDeque::new(), at: 0, base, saved: Some(base), history: 0, typing: None, change: None, saving: None, bar: None, checked: None, mode: 0o600, same: Default::default(), committed: None, marked: Default::default(), unit: Default::default() };
        b.rescan(0);
        b
    }

    /// The buffer as one with unsaved edits: text kept across a stop, not yet on disk.
    pub fn unsaved(mut self) -> Buffer {
        self.saved = None;
        self
    }

    /// Looks at the file on disk; skipped while a save runs, whose own write is not news. A stat that still matches
    /// costs nothing more; a change is read and hashed: a clean buffer reloads, an unsaved one gets the bar.
    pub fn look(&mut self, caret: Pos) -> Looked {
        if self.saving.is_some() {
            return Looked::Same;
        }
        let had = self.bar;
        let md = match home(&self.path).and_then(|(dir, name)| open_in(&dir, &name, nix::libc::O_RDONLY, 0)).and_then(|f| f.metadata()) {
            // a link or a pipe put at the file's name: the file is no longer what was read
            Ok(md) if !md.is_file() => return self.replaced(had),
            Err(e) if e.raw_os_error() == Some(nix::libc::ELOOP) => return self.replaced(had),
            Ok(md) => {
                self.mode = md.mode() & 0o777;
                md
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !self.dirty() {
                    return Looked::Gone;
                }
                self.bar = Some(Bar::Deleted);
                return if had == self.bar { Looked::Same } else { Looked::Bar };
            }
            Err(_) => return Looked::Same,
        };
        if self.disk.same_meta(&md) {
            self.bar = None;
            return if had.is_some() { Looked::Bar } else { Looked::Same };
        }
        // Text taken back to the file's old one by hand is clean under its bar: it follows the file like any clean buffer.
        if self.checked.is_some_and(|c| c.same_meta(&md)) && had.is_some() && self.dirty() {
            return Looked::Same;
        }
        let (now, bytes) = match Stamp::read(&self.path) {
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                if !self.dirty() {
                    return Looked::Gone;
                }
                self.checked = Some(Stamp::meta(&md));
                self.bar = Some(Bar::Changed);
                return if had == self.bar { Looked::Same } else { Looked::Bar };
            }
            Err(_) => return Looked::Same,
        };
        self.checked = Some(now);
        // only its times moved: the same text is the base still
        if now.hash == self.disk.hash && now.len == self.disk.len {
            self.disk = now;
            self.bar = None;
            return if had.is_some() { Looked::Bar } else { Looked::Same };
        }
        if self.dirty() {
            self.bar = Some(Bar::Changed);
            return if had == self.bar { Looked::Same } else { Looked::Bar };
        }
        if self.reload(&bytes, now, caret).is_err() {
            return Looked::Gone;
        }
        Looked::Reloaded
    }

    fn replaced(&mut self, had: Option<Bar>) -> Looked {
        if !self.dirty() {
            return Looked::Gone;
        }
        self.bar = Some(Bar::Changed);
        if had == self.bar { Looked::Same } else { Looked::Bar }
    }

    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// What is open where line `i` starts.
    pub fn carry(&self, i: usize) -> Carry {
        self.carries.get(i).copied().unwrap_or_default()
    }

    /// The file's bytes as the buffer holds them.
    pub fn bytes(&self) -> Vec<u8> {
        bytes(&self.lines, self.bom)
    }

    /// Differs from the file as last read or written: text typed and taken back by hand is clean again.
    pub fn dirty(&self) -> bool {
        let serial = self.serial();
        if self.saved == Some(serial) {
            return false;
        }
        if let Some((s, d, same)) = self.same.get()
            && s == serial
            && d == self.disk
        {
            return !same;
        }
        let parts = || self.bom.then_some(&b"\xef\xbb\xbf"[..]).into_iter().chain(self.lines.iter().flat_map(|l| [l.text.as_bytes(), l.eol.bytes()]));
        let same = parts().map(|p| p.len() as u64).sum::<u64>() == self.disk.len && parts().flatten().fold(FNV, |h, b| fnv(h, *b)) == self.disk.hash;
        self.same.set(Some((serial, self.disk, same)));
        !same
    }

    /// The serial of the text the buffer holds: a save records it, so edits made while it runs stay unsaved.
    pub fn serial(&self) -> u64 {
        self.at.checked_sub(1).map_or(self.base, |i| self.steps[i].id)
    }

    /// The disk now holds the text of serial `serial`, as `disk`.
    pub fn saved_as(&mut self, serial: u64, disk: Stamp) {
        self.saved = Some(serial);
        self.disk = disk;
        self.bar = None;
    }

    /// Keep mine: the file on disk as it now is becomes what the next save writes over.
    pub fn rebase(&mut self, disk: Stamp) {
        self.disk = disk;
        // no step of the history is that file's text any more: an undo back to the old one is not clean
        self.saved = None;
        self.bar = None;
    }

    /// The last splice, once.
    pub fn take_change(&mut self) -> Option<Change> {
        self.change.take()
    }

    /// The line break a new line takes: the one most lines have, LF in a file with none.
    pub fn eol(&self) -> Eol {
        let crlf = self.lines.iter().filter(|l| l.eol == Eol::Crlf).count();
        let lf = self.lines.iter().filter(|l| l.eol == Eol::Lf).count();
        if crlf > lf { Eol::Crlf } else { Eol::Lf }
    }

    pub fn line_len(&self, i: usize) -> usize {
        self.lines.get(i).map_or(0, |l| l.text.chars().count())
    }

    pub fn clamp(&self, p: Pos) -> Pos {
        let line = p.line.min(self.lines.len() - 1);
        Pos::new(line, p.col.min(self.line_len(line)))
    }

    pub fn end(&self) -> Pos {
        end_pos(&self.lines)
    }

    /// The text from `a` to `b`, its line breaks as `\n`.
    pub fn text(&self, a: Pos, b: Pos) -> String {
        self.slice(a, b).iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// The leading blanks of line `i`, which Enter carries to the new line.
    pub fn leading(&self, i: usize) -> String {
        self.lines.get(i).map(|l| l.text.chars().take_while(|c| *c == ' ' || *c == '\t').collect()).unwrap_or_default()
    }

    /// The columns before `p` on its line, tabs to the next multiple of `TAB`.
    pub fn col_of(&self, p: Pos) -> usize {
        self.lines.get(p.line).map_or(0, |l| col_of(&l.text, p.col))
    }

    /// The word around `p`: letters, digits and `_`; else the one character there.
    pub fn word(&self, p: Pos) -> (Pos, Pos) {
        let chars: Vec<char> = self.lines.get(p.line).map(|l| l.text.chars().collect()).unwrap_or_default();
        let w = |c: char| c.is_alphanumeric() || c == '_';
        if !chars.get(p.col).is_some_and(|c| w(*c)) {
            return (p, Pos::new(p.line, (p.col + 1).min(chars.len())));
        }
        let start = (0..p.col).rev().take_while(|i| w(chars[*i])).last().unwrap_or(p.col);
        let end = (p.col..chars.len()).take_while(|i| w(chars[*i])).last().map_or(p.col, |i| i + 1);
        (Pos::new(p.line, start), Pos::new(p.line, end))
    }

    // ceiling: left, right and at_col step one char, so a grapheme of several (an emoji with a modifier) takes a step per part; the way past is unicode-segmentation.
    pub fn left(&self, p: Pos) -> Pos {
        if p.col > 0 {
            Pos::new(p.line, p.col - 1)
        } else if p.line > 0 {
            Pos::new(p.line - 1, self.line_len(p.line - 1))
        } else {
            p
        }
    }

    pub fn right(&self, p: Pos) -> Pos {
        if p.col < self.line_len(p.line) {
            Pos::new(p.line, p.col + 1)
        } else if p.line + 1 < self.lines.len() {
            Pos::new(p.line + 1, 0)
        } else {
            p
        }
    }

    /// Replaces the text from `a` to `b` with `text` (line breaks as `\n`, each new one the file's usual); the caret
    /// was at `caret`. `typed`: a character typed, which joins the last step while typing goes on. Returns the end of `text`.
    pub fn edit(&mut self, a: Pos, b: Pos, text: &str, caret: Pos, typed: bool) -> Pos {
        let (a, b) = (self.clamp(a.min(b)), self.clamp(a.max(b)));
        if a == b && text.is_empty() {
            return a;
        }
        let merge = typed && a == b && !text.contains('\n') && self.at == self.steps.len() && self.typing.is_some_and(|t| t.elapsed() < MERGE);
        let joins = |last: &Step| last.after == a && last.inserted.len() == 1 && last.removed.len() == 1 && last.removed[0].text.is_empty() && last.at.line == a.line;
        if merge && self.steps.back().is_some_and(joins) {
            let end = self.splice(a, b, &frag(text, Eol::None));
            if let Some(last) = self.steps.back_mut() {
                last.inserted[0].text.push_str(text);
                last.after = end;
                last.id = serial();
            }
            self.history += text.len();
            self.typing = Some(Instant::now());
            return end;
        }
        let removed = self.slice(a, b);
        let inserted = frag(text, self.eol());
        let end = self.splice(a, b, &inserted);
        self.push(Step { id: serial(), at: a, removed, inserted, before: caret, after: end, bom: (self.bom, self.bom) });
        self.typing = typed.then(Instant::now);
        end
    }

    pub fn can_undo(&self) -> bool {
        self.at > 0
    }

    pub fn can_redo(&self) -> bool {
        self.at < self.steps.len()
    }

    /// Ends the step typing goes into: a caret move or another key starts a new one.
    pub fn seal(&mut self) {
        self.typing = None;
    }

    pub fn undo(&mut self) -> Option<Pos> {
        self.seal();
        let i = self.at.checked_sub(1)?;
        let s = self.steps[i].clone();
        self.splice(s.at, end_of(s.at, &s.inserted), &s.removed);
        self.bom = s.bom.0;
        self.at = i;
        Some(s.before)
    }

    pub fn redo(&mut self) -> Option<Pos> {
        self.seal();
        let s = self.steps.get(self.at)?.clone();
        self.splice(s.at, end_of(s.at, &s.removed), &s.inserted);
        self.bom = s.bom.1;
        self.at += 1;
        Some(s.after)
    }

    /// The file changed on disk to `bytes`, as `disk`: its text replaces the buffer's as one undo step, and the
    /// buffer is clean against it. Refused, and the buffer unchanged, when the new text is not UTF-8.
    pub fn reload(&mut self, bytes: &[u8], disk: Stamp, caret: Pos) -> Result<(), &'static str> {
        let (new, bom) = parse(bytes)?;
        self.seal();
        self.bar = None;
        self.unit.take();
        // Only what differs goes into history: an appended line costs that line, not the file twice.
        let (len, new_len) = (self.lines.len(), new.len());
        let head = self.lines.iter().zip(&new).take_while(|(a, b)| a == b).count();
        if head == len && head == new_len && bom == self.bom {
            self.disk = disk;
            self.saved = Some(self.serial());
            return Ok(());
        }
        let head = head.min(len - 1).min(new_len - 1);
        let tail = self.lines.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| a == b).count().min(len.min(new_len) - head);
        // within the first line that differs, the characters both start with; not when the change ends on that line
        let shared = |a: &str, b: &str| a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
        let col = if tail > 0 && (len - tail == head || new_len - tail == head) { 0 } else { shared(&self.lines[head].text, &new[head].text) };
        let at = Pos::new(head, col);
        let (old_end, new_end) = if tail == 0 { (self.end(), end_pos(&new)) } else { (Pos::new(len - tail, 0), Pos::new(new_len - tail, 0)) };
        let inserted = slice_of(&new, at, new_end);
        let removed = self.slice(at, old_end);
        let end = self.splice(at, old_end, &inserted);
        let after = self.clamp(shifted(caret, Change { at, old_end, new_end: end }));
        self.push(Step { id: serial(), at, removed, inserted, before: caret, after, bom: (self.bom, bom) });
        self.bom = bom;
        self.disk = disk;
        self.saved = Some(self.serial());
        Ok(())
    }

    /// History in steps and bytes, for the tests of its ceiling.
    #[cfg(test)]
    fn history(&self) -> (usize, usize) {
        (self.steps.len(), self.history)
    }

    fn push(&mut self, s: Step) {
        while self.steps.len() > self.at {
            if let Some(old) = self.steps.pop_back() {
                self.history -= old.size();
            }
        }
        self.history += s.size();
        self.steps.push_back(s);
        self.at += 1;
        while self.steps.len() > 1 && (self.steps.len() > STEPS || self.history > HISTORY) {
            if let Some(old) = self.steps.pop_front() {
                self.history -= old.size();
                self.base = old.id;
                self.at -= 1;
            }
        }
    }

    /// The text from `a` to `b` as lines; the last one ends in `None`.
    fn slice(&self, a: Pos, b: Pos) -> Vec<Line> {
        slice_of(&self.lines, self.clamp(a), self.clamp(b))
    }

    /// Puts `ins` (ending in `None`) in place of the text from `a` to `b`; returns where it ends.
    fn splice(&mut self, a: Pos, b: Pos, ins: &[Line]) -> Pos {
        let (a, b) = (self.clamp(a), self.clamp(b));
        let head = self.lines[a.line].text[..byte_at(&self.lines[a.line].text, a.col)].to_string();
        let tail_line = &self.lines[b.line];
        let (tail, tail_eol) = (tail_line.text[byte_at(&tail_line.text, b.col)..].to_string(), tail_line.eol);
        let n = ins.len().max(1);
        let mut new: Vec<Line> = Vec::with_capacity(n);
        for (i, l) in ins.iter().enumerate() {
            let mut text = if i == 0 { head.clone() } else { String::new() };
            text.push_str(&l.text);
            let eol = if i + 1 == n { tail_eol } else { l.eol };
            if i + 1 == n {
                text.push_str(&tail);
            }
            new.push(Line { text, eol });
        }
        if ins.is_empty() {
            new.push(Line { text: head + &tail, eol: tail_eol });
        }
        let end = if n == 1 {
            Pos::new(a.line, a.col + ins.first().map_or(0, |l| l.text.chars().count()))
        } else {
            Pos::new(a.line + n - 1, ins[n - 1].text.chars().count())
        };
        self.lines.splice(a.line..=b.line, new);
        // the first line still starts where it did
        let entry = self.carry(a.line);
        self.carries.splice(a.line..=b.line, std::iter::repeat_n(entry, n));
        self.change = Some(Change { at: a, old_end: b, new_end: end });
        self.recarry(a.line, a.line + n);
        end
    }

    /// Carries from line `from` on, until a line at or after `until` starts as it did.
    fn recarry(&mut self, from: usize, until: usize) {
        let mut c = self.carry(from);
        for i in from..self.lines.len() {
            self.carries[i] = c;
            let next = crate::preview::carry_after(&self.lines[i].text, self.lang, c);
            if i + 1 >= until && self.carries.get(i + 1) == Some(&next) {
                return;
            }
            c = next;
        }
    }

    fn rescan(&mut self, from: usize) {
        self.carries.resize(self.lines.len(), Carry::default());
        let mut c = self.carry(from);
        for i in from..self.lines.len() {
            self.carries[i] = c;
            c = crate::preview::carry_after(&self.lines[i].text, self.lang, c);
        }
    }
}

/// The text of `lines` from `a` to `b`, both inside it, as lines; the last one ends in `None`.
fn slice_of(lines: &[Line], a: Pos, b: Pos) -> Vec<Line> {
    if a.line == b.line {
        let t = &lines[a.line].text;
        return vec![Line { text: t[byte_at(t, a.col)..byte_at(t, b.col)].into(), eol: Eol::None }];
    }
    let first = &lines[a.line];
    let mut out = vec![Line { text: first.text[byte_at(&first.text, a.col)..].into(), eol: first.eol }];
    out.extend(lines[a.line + 1..b.line].iter().cloned());
    let last = &lines[b.line].text;
    out.push(Line { text: last[..byte_at(last, b.col)].into(), eol: Eol::None });
    out
}

/// The end of `lines`.
fn end_pos(lines: &[Line]) -> Pos {
    let last = lines.len() - 1;
    Pos::new(last, lines[last].text.chars().count())
}

/// `text` as lines, the breaks inside it `eol`, the last ending in `None`.
fn frag(text: &str, eol: Eol) -> Vec<Line> {
    let mut out: Vec<Line> = text.split('\n').map(|t| Line { text: t.into(), eol }).collect();
    if let Some(last) = out.last_mut() {
        last.eol = Eol::None;
    }
    out
}

/// Where lines `f` end when they start at `at`.
fn end_of(at: Pos, f: &[Line]) -> Pos {
    match f {
        [] => at,
        [one] => Pos::new(at.line, at.col + one.text.chars().count()),
        more => Pos::new(at.line + more.len() - 1, more[more.len() - 1].text.chars().count()),
    }
}

fn byte_at(s: &str, ch: usize) -> usize {
    s.char_indices().nth(ch).map_or(s.len(), |(i, _)| i)
}

/// A character's columns on screen, at column `x`: a tab to the next stop; a control character or one that does not
/// show (a zero-width space, a direction mark) one, drawn as a dot. A joiner and a variation selector take none and
/// are not drawn.
pub fn width(c: char, x: usize) -> usize {
    if c == '\t' {
        TAB - x % TAB
    } else if crate::render::is_spoofing(c) {
        1
    } else {
        unicode_width::UnicodeWidthChar::width(c).unwrap_or(1)
    }
}

/// The columns before character `ch` of `text`.
pub fn col_of(text: &str, ch: usize) -> usize {
    text.chars().take(ch).fold(0, |x, c| x + width(c, x))
}

/// The character of `text` at column `x`: the one drawn there, or the end.
// ceiling: a column lands on a char, not a grapheme of several; the way past is unicode-segmentation.
pub fn at_col(text: &str, x: usize) -> usize {
    let mut at = 0;
    for (i, c) in text.chars().enumerate() {
        let w = width(c, at);
        if x < at + w.max(1) {
            // the right half of a wide character is after it
            return if w > 1 && x >= at + w.div_ceil(2) && c != '\t' { i + 1 } else { i };
        }
        at += w;
    }
    text.chars().count()
}

/// Columns the line numbers take, with the gap after them: they widen with the line count.
pub fn gutter(b: &Buffer) -> u16 {
    (b.lines.len().to_string().len() + 1) as u16
}

/// Rows of text in an editor drawn in `area`: the last row is its status line.
pub fn text_rows(area: ratatui::layout::Rect) -> usize {
    area.height.saturating_sub(1) as usize
}

/// What the view shows over the text besides the caret and the selection.
#[derive(Default)]
pub struct Over<'a> {
    /// The text has the keys.
    pub focused: bool,
    /// Where the matches of Find start, in order, and their length in characters.
    pub hits: &'a [Pos],
    pub len: usize,
}

/// Draws `b` in `area` as caret `c` sees it: line numbers with the marks against the last commit, the text in the
/// preview's colours, the matches, the selection, and `foot` on the last row. Returns where the terminal's cursor goes
/// while the text has the keys and the caret is in view.
pub fn draw(cells: &mut ratatui::buffer::Buffer, area: ratatui::layout::Rect, b: &Buffer, c: &Caret, over: &Over, foot: &str, theme: &crate::render::Theme) -> Option<(u16, u16)> {
    use ratatui::style::{Modifier, Style};
    let area = area.intersection(cells.area);
    let w = area.width as usize;
    if w == 0 || area.height == 0 {
        return None;
    }
    let gut = gutter(b) as usize;
    let cols = w.saturating_sub(gut);
    let sel = c.selection();
    let chosen = |p: Pos| sel.is_some_and(|(s, e)| p >= s && p < e);
    let picked = |st: Style| st.bg(theme.fill).fg(theme.on_fill);
    let found = |p: Pos| over.hits.partition_point(|h| *h <= p).checked_sub(1).is_some_and(|i| over.hits[i].line == p.line && p.col < over.hits[i].col + over.len);
    let pair = if over.focused { b.pair(c.pos) } else { None };
    let marks = b.marks();
    let plain = Style::default().fg(theme.text);
    let mut cursor = None;
    let (mut row, rows) = (0, text_rows(area));
    for (i, line) in b.lines.iter().enumerate().skip(c.top) {
        if row >= rows {
            break;
        }
        let starts = rows::starts(&line.text, c.wrap);
        let sub = if i == c.top { c.sub.min(starts.len() - 1) } else { 0 };
        let top = row;
        // where the line's row `n` is drawn, while it is in view
        let y_of = |n: usize| (n >= sub && top + n - sub < rows).then(|| area.y + (top + n - sub) as u16);
        // the column a row starts at
        let left_of = |n: usize| if c.wrap.is_some() { starts[n].1 } else { c.left };
        row += starts.len() - sub;
        // a wrapped row has no number of its own: the gutter counts file lines
        if let Some(y) = y_of(0) {
            let here = over.focused && c.pos.line == i;
            cells.set_stringn(area.x, y, format!("{:>d$} ", i + 1, d = gut - 1), w, Style::default().fg(if here { theme.text } else { theme.faint }));
        }
        if cols == 0 {
            continue;
        }
        let x0 = area.x + gut as u16;
        if let Ok(m) = marks.binary_search_by_key(&i, |m| m.0) {
            let (sign, colour, drawn) = match marks[m].1 {
                marks::Mark::Added => ("▎", theme.ok, starts.len()),
                marks::Mark::Changed => ("▎", theme.warn, starts.len()),
                marks::Mark::Gone => ("▔", theme.bad, 1),
            };
            for y in (0..drawn).filter_map(y_of) {
                cells.set_stringn(x0 - 1, y, sign, 1, Style::default().fg(colour));
            }
        }
        let runs = if line.text.len() > LONG { vec![(line.text.as_str(), plain)] } else { crate::preview::runs(&line.text, b.lang(), b.carry(i), theme) };
        let (mut x, mut ch, mut n) = (0usize, 0usize, 0usize);
        // Where the last character was drawn whole: a combining mark after it joins its cell.
        let mut last: Option<(u16, u16)> = None;
        'line: for (seg, st) in runs {
            for k in seg.chars() {
                if starts.get(n + 1).is_some_and(|s| s.0 <= ch) {
                    n += 1;
                }
                if top + n >= rows + sub {
                    break 'line;
                }
                let left = left_of(n);
                let wd = width(k, x);
                if wd == 0 {
                    // ceiling: a cell holds its character and marks up to 32 bytes; more marks on one character are not drawn.
                    // A joiner or an emoji selector may widen what the terminal draws, so neither joins the cell.
                    if !matches!(k, '\u{200d}' | '\u{fe0f}')
                        && let Some(cell) = last.and_then(|at| cells.cell_mut(at)).filter(|cell| cell.symbol().len() + k.len_utf8() <= 32)
                    {
                        let joined = format!("{}{k}", cell.symbol());
                        cell.set_symbol(&joined);
                    }
                    ch += 1;
                    continue;
                }
                last = None;
                if let Some(y) = y_of(n)
                    && x + wd > left
                    && x < left + cols
                {
                    let p = Pos::new(i, ch);
                    let st = if chosen(p) {
                        picked(st)
                    } else if found(p) {
                        st.fg(theme.text).bg(theme.slab)
                    } else if pair.is_some_and(|(q, r)| q == p || r == p) {
                        st.fg(theme.accent).add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                    } else {
                        st
                    };
                    let at = x0 + x.saturating_sub(left) as u16;
                    let whole = x >= left && x + wd <= left + cols;
                    if k == '\t' || !whole {
                        let n = (x + wd).min(left + cols) - x.max(left);
                        cells.set_stringn(at, y, " ".repeat(n), n, st);
                    } else if crate::render::is_spoofing(k) {
                        cells.set_stringn(at, y, "·", 1, st.fg(theme.faint));
                    } else {
                        let mut tmp = [0u8; 4];
                        cells.set_stringn(at, y, k.encode_utf8(&mut tmp), wd, st);
                        last = Some((at, y));
                    }
                }
                x += wd;
                ch += 1;
            }
        }
        // the cell of the line's column `x` on its row `n`, while it is in view
        let cell = |n: usize, x: usize| y_of(n).filter(|_| x >= left_of(n) && x < left_of(n) + cols).map(|y| (x0 + (x - left_of(n)) as u16, y));
        // a line break inside the selection shows as one cell after the text
        if i + 1 < b.lines.len()
            && chosen(Pos::new(i, b.line_len(i)))
            && let Some((x, y)) = cell(starts.len() - 1, col_of(&line.text, usize::MAX))
        {
            cells.set_stringn(x, y, " ", 1, picked(plain));
        }
        if over.focused && c.pos.line == i {
            cursor = cell(rows::row_of(&starts, c.pos.col), b.col_of(c.pos));
        }
    }
    cells.set_stringn(area.x, area.bottom() - 1, foot, w, Style::default().fg(if over.focused { theme.muted } else { theme.faint }));
    cursor
}

/// Why a save did not write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The file is not what the buffer was based on.
    Changed,
    Deleted,
    Failed(String),
}

impl Refused {
    pub fn say(&self) -> String {
        match self {
            Refused::Changed => "changed on disk".into(),
            Refused::Deleted => "deleted on disk".into(),
            Refused::Failed(e) => e.clone(),
        }
    }
}

/// A save for the worker: `bytes` go to `path` if it is still `base` (None: the file is written anew, Save again).
pub struct Save {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub base: Option<Stamp>,
    /// The permission bits a file written anew gets.
    pub mode: u32,
    /// The serial of the text the bytes are.
    pub serial: u64,
}

/// Runs off the loop: the disk is checked against the save's base, the full stamp and the hash, then written.
pub fn save(s: &Save) -> Result<Stamp, Refused> {
    // a text grown past the limit in the editor would write a file no buffer can read back
    if s.bytes.len() as u64 > MAX {
        return Err(Refused::Failed(TOO_LARGE.into()));
    }
    let failed = |e: std::io::Error| Refused::Failed(e.to_string());
    // one handle on the folder for the check and the write: the path is not resolved a second time between them
    let (dir, name) = match home(&s.path) {
        Ok(h) => h,
        Err(e) if s.base.is_some() && e.kind() == std::io::ErrorKind::NotFound => return Err(Refused::Deleted),
        Err(e) => return Err(failed(e)),
    };
    let Some(base) = s.base else {
        return match create(&dir, &name, &s.bytes, s.mode) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Refused::Changed),
            done => done.map_err(failed),
        };
    };
    match Stamp::read_in(&dir, &name) {
        Ok((now, _)) if now == base => {}
        Ok(_) => return Err(Refused::Changed),
        Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => return Err(Refused::Changed),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refused::Deleted),
        Err(e) => return Err(failed(e)),
    }
    write_in(&dir, &name, &s.bytes).map_err(failed)
}

/// The file anew in its folder, for Save again after it was deleted; never over a file or a link that is there.
fn create(dir: &std::fs::File, name: &std::ffi::CStr, bytes: &[u8], mode: u32) -> std::io::Result<Stamp> {
    let mut f = open_in(dir, name, nix::libc::O_WRONLY | nix::libc::O_CREAT | nix::libc::O_EXCL, mode & 0o777)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(Stamp::of(&f.metadata()?, bytes))
}

/// Whether a save writes into the file itself rather than a new file renamed over it: a file with other hard links,
/// one another user owns, or one in a folder the person cannot write keeps its inode.
pub fn in_place(nlink: u64, owner: u32, me: u32, dir_writable: bool) -> bool {
    nlink > 1 || owner != me || !dir_writable
}

/// Writes `bytes` to the regular file `path`: into a temp file beside it that takes the file's metadata (mode, ACL,
/// extended attributes), renamed over it; or in place when `in_place` says so or the metadata cannot be copied.
/// The stamp is the written file's own, never a read of the path after.
// ceiling: a rename gives the file a new inode, so a `tail -f` or an editor watching the old one sees nothing new; in place can leave half a file on power loss.
#[cfg(test)]
pub(crate) fn write(path: &Path, bytes: &[u8]) -> std::io::Result<Stamp> {
    let (dir, name) = home(path)?;
    write_in(&dir, &name, bytes)
}

fn write_in(dir: &std::fs::File, name: &std::ffi::CStr, bytes: &[u8]) -> std::io::Result<Stamp> {
    use std::os::fd::AsRawFd as _;
    let src = open_in(dir, name, nix::libc::O_RDONLY, 0)?;
    let md = src.metadata()?;
    if !md.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    // SAFETY: the descriptor is open and the name is a NUL-terminated literal.
    let dir_ok = unsafe { nix::libc::faccessat(dir.as_raw_fd(), c".".as_ptr(), nix::libc::W_OK, 0) } == 0;
    if !in_place(md.nlink(), md.uid(), crate::policy::owner_uid(), dir_ok)
        && let Some(done) = atomic(dir, name, &src, bytes)?
    {
        return Ok(done);
    }
    // opened without cutting it, and cut only once it is seen to be the file that was read
    let mut f = open_in(dir, name, nix::libc::O_WRONLY, 0)?;
    let now = f.metadata()?;
    if (now.dev(), now.ino()) != (md.dev(), md.ino()) {
        return Err(std::io::Error::other("the file was replaced while it was saved"));
    }
    f.set_len(0)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(Stamp::of(&f.metadata()?, bytes))
}

static TEMPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// Makes the next atomic write fail once its temp file exists.
    static FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The rename write; None when the metadata could not be copied, so the caller writes in place. The temp file never
/// outlives a failure.
fn atomic(dir: &std::fs::File, name: &std::ffi::CStr, src: &std::fs::File, bytes: &[u8]) -> std::io::Result<Option<Stamp>> {
    use std::os::fd::AsRawFd;
    let n = TEMPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::ffi::CString::new(format!(".{}.nerd-tmp-{}-{n}", name.to_string_lossy(), std::process::id())).map_err(std::io::Error::other)?;
    let mut f = open_in(dir, &tmp, nix::libc::O_WRONLY | nix::libc::O_CREAT | nix::libc::O_EXCL, 0o600)?;
    // Once renamed, `f` is the person's file: a failure after that must not empty it.
    let mut renamed = false;
    let done = (|| {
        // SAFETY: both descriptors are open for the call; a null state is allowed.
        let copied = unsafe { nix::libc::fcopyfile(src.as_raw_fd(), f.as_raw_fd(), std::ptr::null_mut(), nix::libc::COPYFILE_METADATA) };
        if copied != 0 {
            return Ok(None);
        }
        #[cfg(test)]
        if FAIL.with(|c| c.replace(false)) {
            return Err(std::io::Error::other("a write that failed on purpose"));
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        // SAFETY: the folder is open and both names are NUL-terminated.
        if unsafe { nix::libc::renameat(dir.as_raw_fd(), tmp.as_ptr(), dir.as_raw_fd(), name.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        renamed = true;
        Ok(Some(Stamp::of(&f.metadata()?, bytes)))
    })();
    if !renamed {
        // Emptied first: where a copied access list forbids removing it, no unsaved text stays in it.
        let _ = f.set_len(0);
        // SAFETY: as above. The flags go first: a copied "locked" flag would keep the temp file from being removed.
        unsafe {
            nix::libc::fchflags(f.as_raw_fd(), 0);
            nix::libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0);
        }
    }
    if matches!(done, Ok(None)) {
        crate::log::warn("save: the file's metadata could not be copied; written in place");
    }
    done
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn tmp(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!("nerd-edit-{tag}-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn buf(bytes: &[u8]) -> Buffer {
        Buffer::from_bytes(PathBuf::from("/x.txt"), bytes, Stamp::default()).unwrap()
    }

    const SAMPLES: &[&[u8]] = &[
        b"",
        b"one\ntwo\n",
        b"one\r\ntwo\r\n",
        b"lf\ncrlf\r\nlf\nnone",
        b"no final newline",
        b"\xef\xbb\xbfbom\r\nline",
        b"\ttab\n\t\tdeeper\n",
        b"\n\n\r\n",
        b"lone \r inside\r",
        "кириллица\nи 😀 emoji\n".as_bytes(),
    ];

    #[test]
    fn every_kind_of_file_comes_back_byte_for_byte() {
        for s in SAMPLES {
            let (lines, bom) = parse(s).unwrap();
            assert_eq!(bytes(&lines, bom), *s, "{:?}", String::from_utf8_lossy(s));
        }
        let b = buf(b"\xef\xbb\xbfa");
        assert!(b.bom && b.lines[0].text == "a", "the mark is a flag, never a character the caret reaches");
    }

    #[test]
    fn text_typed_and_taken_back_by_hand_is_clean_again() {
        for s in SAMPLES {
            let disk = Stamp { len: s.len() as u64, hash: hash(s), ..Stamp::default() };
            let mut b = Buffer::from_bytes(PathBuf::from("/x.txt"), s, disk).unwrap();
            let end = b.end();
            let at = b.edit(end, end, "x", end, true);
            assert!(b.dirty(), "a character typed");
            b.edit(end, at, "", at, false);
            assert!(!b.dirty() && b.can_undo(), "and erased: the file's own text, with the history kept");
            b.undo();
            assert!(b.dirty(), "undo brings the character back");
            // kept across a stop with the text the file already holds
            assert!(!Buffer::from_bytes(PathBuf::from("/x.txt"), s, disk).unwrap().unsaved().dirty());
            let mut b = Buffer::from_bytes(PathBuf::from("/x.txt"), s, disk).unwrap();
            b.edit(Pos::default(), Pos::default(), "x", Pos::default(), false);
            b.saved_as(b.serial(), Stamp { len: s.len() as u64 + 1, hash: hash(&b.bytes()), ..Stamp::default() });
            b.edit(Pos::default(), Pos::new(0, 1), "", Pos::default(), false);
            assert!(b.dirty(), "the text the file held before the save is not what it holds now");
        }
    }

    #[test]
    fn keep_mine_leaves_no_step_clean_and_a_selector_or_joiner_joins_no_cell() {
        let stamp = |s: &[u8]| Stamp { len: s.len() as u64, hash: hash(s), ..Stamp::default() };
        let mut b = Buffer::from_bytes(PathBuf::from("/x.txt"), b"one\n", stamp(b"one\n")).unwrap();
        b.edit(Pos::default(), Pos::default(), "x", Pos::default(), false);
        b.rebase(stamp(b"two\n"));
        b.undo();
        assert!(b.dirty(), "one is not the two the file now holds");

        let b = buf("a\u{fe0f}b\u{200d}c\u{301}".as_bytes());
        let area = ratatui::layout::Rect::new(0, 0, 20, 3);
        let mut cells = ratatui::buffer::Buffer::empty(area);
        draw(&mut cells, area, &b, &Caret::default(), &Over::default(), "", &crate::render::Theme::dark());
        let row: Vec<&str> = (2..5).map(|x| cells[(x, 0)].symbol()).collect();
        assert_eq!(row, ["a", "b", "c\u{301}"]);
    }

    #[test]
    fn an_edit_undone_gives_back_the_exact_bytes_of_every_kind_of_file() {
        for s in SAMPLES {
            let mut b = buf(s);
            let end = b.end();
            b.edit(Pos::new(0, 0), end, "x\ny", Pos::default(), false);
            b.edit(Pos::new(0, 1), Pos::new(1, 0), "", Pos::default(), false);
            assert!(b.dirty());
            while b.undo().is_some() {}
            assert_eq!(b.bytes(), *s);
            assert!(!b.dirty(), "undo back to the saved text is clean");
            while b.redo().is_some() {}
            assert_eq!(b.bytes(), if s.starts_with(b"\xef\xbb\xbf") { &b"\xef\xbb\xbfxy"[..] } else { b"xy" });
        }
    }

    #[test]
    fn a_new_line_takes_the_ending_most_lines_have() {
        let mut b = buf(b"a\r\nb\r\nc\n");
        b.edit(Pos::new(0, 1), Pos::new(0, 1), "\n", Pos::default(), false);
        assert_eq!(b.bytes(), b"a\r\n\r\nb\r\nc\n");
        let mut e = buf(b"");
        e.edit(Pos::default(), Pos::default(), "a\nb", Pos::default(), false);
        assert_eq!(e.bytes(), b"a\nb", "LF in a file with none");
    }

    #[test]
    fn characters_typed_on_one_line_are_one_step_until_a_move() {
        let mut b = buf(b"");
        let mut at = Pos::default();
        for c in ["a", "b", "c"] {
            at = b.edit(at, at, c, at, true);
        }
        b.seal();
        at = b.edit(at, at, "d", at, true);
        assert_eq!(at, Pos::new(0, 4));
        assert_eq!(b.undo(), Some(Pos::new(0, 3)));
        assert_eq!(b.bytes(), b"abc");
        assert_eq!(b.undo(), Some(Pos::new(0, 0)));
        assert_eq!(b.bytes(), b"");
        assert!(!b.dirty());
    }

    #[test]
    fn a_reload_is_one_step_that_undo_takes_back_and_the_disk_is_clean_against_it() {
        let mut b = buf(b"one\ntwo\n");
        b.edit(Pos::new(0, 3), Pos::new(0, 3), "!", Pos::default(), false);
        b.reload(b"one\ntwo\nthree\n", Stamp::default(), Pos::new(1, 1)).unwrap();
        assert_eq!(b.bytes(), b"one\ntwo\nthree\n");
        assert!(!b.dirty());
        b.undo();
        assert_eq!(b.bytes(), b"one!\ntwo\n", "a mistaken reload or discard can be undone");
        assert!(b.dirty());
        b.undo();
        assert_eq!(b.bytes(), b"one\ntwo\n");
        b.redo();
        b.redo();
        assert_eq!(b.bytes(), b"one\ntwo\nthree\n");
        assert!(!b.dirty());
        assert!(b.reload(b"\xff", Stamp::default(), Pos::default()).is_err());
        assert_eq!(b.bytes(), b"one\ntwo\nthree\n");
        let mut m = buf(b"a\nb\nc");
        m.reload(b"\xef\xbb\xbfa\r\nB\nc", Stamp::default(), Pos::default()).unwrap();
        assert_eq!(m.bytes(), b"\xef\xbb\xbfa\r\nB\nc");
        m.undo();
        assert_eq!(m.bytes(), b"a\nb\nc");
    }

    #[test]
    fn appends_reloaded_a_thousand_times_keep_the_history_small() {
        let mut text = "x".repeat(1024 * 1024);
        let mut b = buf(text.as_bytes());
        for i in 0..1000 {
            text.push_str(&format!("\nline {i}"));
            b.reload(text.as_bytes(), Stamp::default(), Pos::default()).unwrap();
        }
        let (steps, bytes) = b.history();
        assert_eq!(steps, 1000);
        assert!(bytes < 1024 * 1024, "only the appended parts: {bytes}");
        assert_eq!(b.bytes(), text.as_bytes());
    }

    #[test]
    fn history_past_its_ceiling_drops_its_oldest_steps() {
        let mut b = buf(b"");
        let big = "y".repeat(5 * 1024 * 1024);
        for _ in 0..20 {
            let end = b.end();
            b.edit(Pos::default(), end, &big, Pos::default(), false);
        }
        let (steps, bytes) = b.history();
        assert!(bytes <= HISTORY, "{bytes}");
        assert!(steps < 20);
        while b.undo().is_some() {}
        assert!(b.dirty(), "the saved text fell out of the history");
    }

    fn full(b: &Buffer) -> Vec<Carry> {
        let mut c = Carry::default();
        b.lines
            .iter()
            .map(|l| {
                let entry = c;
                c = crate::preview::carry_after(&l.text, b.lang, c);
                entry
            })
            .collect()
    }

    #[test]
    fn colours_after_an_edit_are_those_of_a_full_scan() {
        let mut b = Buffer::from_bytes(PathBuf::from("/a.rs"), b"fn a() {}\nlet x = 1;\n// end\nfn b() {}\n", Stamp::default()).unwrap();
        for (a, z, t) in [(Pos::new(1, 0), Pos::new(1, 0), "/* open\n"), (Pos::new(3, 0), Pos::new(3, 0), "*/"), (Pos::new(0, 0), Pos::new(2, 0), ""), (Pos::new(0, 0), Pos::new(0, 0), "/*")] {
            b.edit(a, z, t, Pos::default(), false);
            assert_eq!(b.carries, full(&b), "after {t:?}");
            assert_eq!(b.carries.len(), b.lines.len());
        }
        while b.undo().is_some() {
            assert_eq!(b.carries, full(&b));
        }
    }

    #[test]
    fn carets_elsewhere_keep_their_place_in_the_text() {
        let mut b = buf(b"aaa\nbbb\nccc\n");
        let mut other = Caret::at(Pos::new(2, 1));
        b.edit(Pos::new(0, 1), Pos::new(1, 1), "", Pos::default(), false);
        other.shift(b.take_change().unwrap(), &b);
        assert_eq!(other.pos, Pos::new(1, 1));
        let mut past = Caret { pos: Pos::new(1, 3), anchor: Some(Pos::new(0, 0)), top: 9, ..Caret::default() };
        b.edit(Pos::new(0, 0), b.end(), "", Pos::default(), false);
        past.shift(b.take_change().unwrap(), &b);
        assert_eq!((past.pos, past.anchor, past.top), (Pos::new(0, 0), Some(Pos::new(0, 0)), 0), "clamped to what is left");
    }

    #[test]
    fn the_view_scrolls_sideways_only_while_the_caret_needs_it() {
        let b = buf(b"0123456789abcdef\nxy\n");
        let mut c = Caret::at(Pos::new(0, 14));
        c.follow(&b, 5, 10);
        assert_eq!(c.left, 5, "the caret at the far end is in sight");
        c.pos = Pos::new(1, 1);
        c.follow(&b, 5, 10);
        assert_eq!(c.left, 0, "a caret that fits unscrolled shows lines from their start");
        c.pos = Pos::new(0, 14);
        c.follow(&b, 5, 10);
        c.follow(&b, 5, 40);
        assert_eq!(c.left, 0, "a wider view takes the scroll back");
    }

    #[test]
    fn columns_count_tabs_to_their_stop_and_wide_characters_twice() {
        assert_eq!(col_of("\tab", 1), 4);
        assert_eq!(col_of("a\tb", 2), 4);
        assert_eq!(col_of("日本", 2), 4);
        assert_eq!(at_col("a\tb", 2), 1, "a click inside a tab lands before it");
        assert_eq!(at_col("a\tb", 4), 2);
        assert_eq!(at_col("日本", 3), 2, "the right half of a wide character is after it");
        assert_eq!(at_col("ab", 9), 2);
    }

    #[test]
    fn a_read_only_file_a_large_one_and_one_that_is_not_text_are_not_edited() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("refuse");
        let ro = d.join("ro.txt");
        std::fs::write(&ro, "x").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(Buffer::open(&ro).err().as_deref(), Some(READ_ONLY));
        let big = d.join("big.txt");
        std::fs::write(&big, vec![b'a'; MAX as usize + 1]).unwrap();
        assert_eq!(Buffer::open(&big).err().as_deref(), Some(TOO_LARGE));
        let bin = d.join("bin.txt");
        std::fs::write(&bin, b"a\xffb").unwrap();
        assert_eq!(Buffer::open(&bin).err().as_deref(), Some(NOT_TEXT));
        std::fs::write(&bin, b"a\0b").unwrap();
        assert_eq!(Buffer::open(&bin).err().as_deref(), Some(NOT_TEXT));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_text_grown_past_the_limit_is_not_saved_and_says_why() {
        let d = tmp("grown");
        let f = d.join("a.txt");
        std::fs::write(&f, "a\n").unwrap();
        let b = Buffer::open(&f).unwrap();
        let big = Save { path: f.clone(), bytes: vec![b'a'; MAX as usize + 1], base: Some(b.disk), mode: b.mode, serial: b.serial() };
        assert_eq!(save(&big).map(|_| ()), Err(Refused::Failed(TOO_LARGE.into())));
        assert_eq!(std::fs::read(&f).unwrap(), b"a\n", "the file stays as it was");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_past_the_limit_is_never_read_in_part_and_a_save_over_it_is_refused() {
        let d = tmp("past-limit");
        let f = d.join("a.txt");
        std::fs::write(&f, b"one\n").unwrap();
        let mut b = Buffer::open(&f).unwrap();
        b.edit(Pos::default(), Pos::default(), "!", Pos::default(), false);
        let big = vec![b'a'; MAX as usize + 10];
        std::fs::write(&f, &big).unwrap();
        assert_eq!(Stamp::read(&f).map(|_| ()).unwrap_err().kind(), std::io::ErrorKind::FileTooLarge);
        assert_eq!(save(&job(&b)), Err(Refused::Changed));
        assert_eq!(b.look(Pos::default()), Looked::Bar, "the unsaved edits get the bar");
        assert_eq!((b.bar, b.bytes()), (Some(Bar::Changed), b"!one\n".to_vec()));
        let mut clean = Buffer::from_bytes(f.clone(), b"x", Stamp::default()).unwrap();
        assert_eq!(clean.look(Pos::default()), Looked::Gone, "a clean buffer of it goes, never cut to the limit");
        assert_eq!(std::fs::read(&f).unwrap().len(), big.len());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_save_marks_clean_only_the_text_it_wrote() {
        let mut b = buf(b"one");
        b.edit(Pos::new(0, 3), Pos::new(0, 3), "A", Pos::default(), false);
        let written = b.serial();
        // while the save runs: undo, and another edit in the same place of the history
        b.undo();
        b.edit(Pos::new(0, 3), Pos::new(0, 3), "Z", Pos::default(), false);
        b.saved_as(written, Stamp::default());
        assert!(b.dirty(), "oneZ is not the oneA the disk holds");
        b.saved_as(b.serial(), Stamp::default());
        let mut at = b.end();
        at = b.edit(at, at, "x", at, true);
        let typed = b.serial();
        b.edit(at, at, "y", at, true);
        b.saved_as(typed, Stamp::default());
        assert!(b.dirty(), "a typing step that grew after its save is not what was written");
    }

    fn typed(f: &Path) -> Buffer {
        let mut b = Buffer::open(f).unwrap();
        b.edit(Pos::default(), Pos::default(), "x", Pos::default(), true);
        b
    }

    #[test]
    fn a_combining_mark_is_drawn_on_the_character_before_it_and_one_that_does_not_show_as_a_dot() {
        let b = Buffer::from_bytes(PathBuf::from("/x/a.txt"), "e\u{301}a\u{200b}b".as_bytes(), Stamp::default()).unwrap();
        let area = ratatui::layout::Rect::new(0, 0, 20, 3);
        let mut cells = ratatui::buffer::Buffer::empty(area);
        draw(&mut cells, area, &b, &Caret::default(), &Over::default(), "", &crate::render::Theme::dark());
        let row: Vec<&str> = (2..6).map(|x| cells[(x, 0)].symbol()).collect();
        assert_eq!(row, ["e\u{301}", "a", "·", "b"]);
    }

    #[test]
    fn a_character_that_does_not_show_takes_a_cell() {
        assert_eq!(col_of("a\u{200b}\u{202e}b", 3), 3, "a zero-width space and a direction mark, one cell each");
        assert_eq!(col_of("a\u{7}b", 2), 2);
    }

    #[test]
    fn a_pipe_put_where_the_file_was_is_never_waited_on() {
        let d = tmp("pipe");
        let f = d.join("a.txt");
        std::fs::write(&f, "a\n").unwrap();
        let mut b = typed(&f);
        std::fs::remove_file(&f).unwrap();
        nix::unistd::mkfifo(&f, nix::sys::stat::Mode::S_IRWXU).unwrap();
        // each of these would hang this test if the open waited for a writer
        assert_eq!((b.look(Pos::default()), b.bar), (Looked::Bar, Some(Bar::Changed)), "the file is no longer what was read");
        assert!(Stamp::read(&f).is_err());
        assert!(matches!(save(&job(&b)), Err(Refused::Failed(_))));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_link_put_where_the_folder_was_is_never_followed_out() {
        let d = tmp("swap");
        let (inside, outside) = (d.join("p"), d.join("outside"));
        for dir in [&inside, &outside] {
            std::fs::create_dir(dir).unwrap();
        }
        let f = inside.join("a.txt");
        std::fs::write(&f, "mine\n").unwrap();
        std::fs::write(outside.join("a.txt"), "theirs\n").unwrap();
        let mut clean = Buffer::open(&f).unwrap();
        let mut b = typed(&f);
        std::fs::rename(&inside, d.join("away")).unwrap();
        std::os::unix::fs::symlink(&outside, &inside).unwrap();
        assert_eq!(clean.look(Pos::default()), Looked::Gone, "a clean buffer goes; it never takes the other file's text");
        assert_eq!((b.look(Pos::default()), b.bar), (Looked::Bar, Some(Bar::Deleted)), "to the buffer its file is gone");
        assert_eq!(Stamp::read(&f).unwrap_err().to_string(), MOVED, "Keep mine has nothing to keep over");
        assert_eq!(save(&job(&b)), Err(Refused::Deleted));
        std::fs::remove_file(outside.join("a.txt")).unwrap();
        assert_eq!(save(&Save { base: None, ..job(&b) }), Err(Refused::Failed(MOVED.into())), "Save again writes nothing through the link");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing was made outside");
        // a link at the file's own name is not followed either
        std::fs::remove_file(&inside).unwrap();
        std::fs::rename(d.join("away"), &inside).unwrap();
        std::fs::write(outside.join("o.txt"), "theirs\n").unwrap();
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(outside.join("o.txt"), &f).unwrap();
        assert!(matches!(save(&job(&b)), Err(Refused::Failed(_))));
        assert_eq!(save(&Save { base: None, ..job(&b) }), Err(Refused::Changed), "Save again never writes over what is there");
        assert_eq!(std::fs::read(outside.join("o.txt")).unwrap(), b"theirs\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_that_cannot_be_listed_and_the_data_volume_s_own_path_are_still_the_file_s_folder() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tmp("search");
        let f = d.join("in").join("a.txt");
        std::fs::create_dir(d.join("in")).unwrap();
        std::fs::write(&f, "a\n").unwrap();
        std::fs::set_permissions(d.join("in"), std::fs::Permissions::from_mode(0o300)).unwrap();
        let b = typed(&f);
        assert!(save(&job(&b)).is_ok(), "searched, not listed");
        std::fs::set_permissions(d.join("in"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let data = Path::new("/System/Volumes/Data").join(f.strip_prefix("/").unwrap());
        if data.exists() {
            assert!(Stamp::read(&data).is_ok(), "the same folder under the data volume's prefix");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn save_again_keeps_the_mode_and_a_locked_file_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tmp("mode");
        let f = d.join("key.txt");
        std::fs::write(&f, "k=v\n").unwrap();
        let mut b = typed(&f);
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        b.look(Pos::default());
        std::fs::remove_file(&f).unwrap();
        save(&Save { base: None, ..job(&b) }).unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o777, 0o600, "a closed file comes back as closed as it was");
        let mut b = typed(&f);
        let c = std::ffi::CString::new(f.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { nix::libc::chflags(c.as_ptr(), nix::libc::UF_IMMUTABLE) }, 0);
        let (now, _) = Stamp::read(&f).unwrap();
        b.rebase(now);
        assert!(save(&job(&b)).is_err(), "a locked file is not written");
        // SAFETY: as above.
        assert_eq!(unsafe { nix::libc::chflags(c.as_ptr(), 0) }, 0);
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from("key.txt")], "no temp file with the unsaved text stays");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn job(b: &Buffer) -> Save {
        Save { path: b.path.clone(), bytes: b.bytes(), base: Some(b.disk), mode: b.mode, serial: b.serial() }
    }

    #[test]
    fn a_save_writes_the_buffer_and_the_disk_is_its_base_after() {
        let d = tmp("save");
        let f = d.join("a.txt");
        std::fs::write(&f, b"one\r\ntwo").unwrap();
        let mut b = Buffer::open(&f).unwrap();
        b.edit(Pos::new(1, 3), Pos::new(1, 3), "\nthree", Pos::default(), false);
        let s = job(&b);
        let stamp = save(&s).unwrap();
        b.saved_as(s.serial, stamp);
        assert_eq!(std::fs::read(&f).unwrap(), b"one\r\ntwo\r\nthree");
        assert!(!b.dirty());
        assert_eq!(Stamp::read(&f).unwrap().0, b.disk, "the stamp from the written file is the disk's");
        b.edit(Pos::new(0, 0), Pos::new(0, 0), "0", Pos::default(), false);
        assert!(save(&job(&b)).is_ok(), "the next save is not refused by nerd's own write");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_save_refuses_a_file_changed_with_its_length_and_time_kept_or_replaced_or_deleted() {
        let d = tmp("refused");
        let f = d.join("a.txt");
        std::fs::write(&f, b"agent").unwrap();
        let mut b = Buffer::open(&f).unwrap();
        b.edit(Pos::default(), Pos::default(), "x", Pos::default(), false);
        let then = std::fs::metadata(&f).unwrap().modified().unwrap();
        // the same length, and the time of change set back
        std::fs::write(&f, b"AGENT").unwrap();
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(then).unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().modified().unwrap(), then);
        assert_eq!(save(&job(&b)), Err(Refused::Changed));
        assert_eq!(std::fs::read(&f).unwrap(), b"AGENT");
        // the same bytes in a new file renamed over it
        let mut c = Buffer::open(&f).unwrap();
        c.edit(Pos::default(), Pos::default(), "x", Pos::default(), false);
        std::fs::write(d.join("new"), b"AGENT").unwrap();
        std::fs::rename(d.join("new"), &f).unwrap();
        assert_eq!(save(&job(&c)), Err(Refused::Changed));
        std::fs::remove_file(&f).unwrap();
        assert_eq!(save(&job(&c)), Err(Refused::Deleted));
        assert!(!f.exists());
        let again = Save { base: None, ..job(&c) };
        assert!(save(&again).is_ok(), "Save again writes the path anew");
        assert_eq!(std::fs::read(&f).unwrap(), b"xAGENT");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hard_linked_file_and_one_owned_by_another_are_written_in_place() {
        assert!(in_place(2, 501, 501, true));
        assert!(in_place(1, 0, 501, true));
        assert!(in_place(1, 501, 501, false));
        assert!(!in_place(1, 501, 501, true));
        let d = tmp("links");
        let f = d.join("a.txt");
        std::fs::write(&f, b"old").unwrap();
        std::fs::hard_link(&f, d.join("b.txt")).unwrap();
        let ino = std::fs::metadata(&f).unwrap().ino();
        write(&f, b"new").unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().ino(), ino);
        assert_eq!(std::fs::read(d.join("b.txt")).unwrap(), b"new", "the other link sees it");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
        let out = std::process::Command::new("/usr/bin/xattr").args(["-p", name]).arg(path).output().ok()?;
        out.status.success().then_some(out.stdout)
    }

    #[test]
    fn a_save_keeps_the_files_mode_and_extended_attributes_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("meta");
        let f = d.join("a.txt");
        std::fs::write(&f, b"old").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(std::process::Command::new("/usr/bin/xattr").args(["-w", "org.nerd.test", "kept"]).arg(&f).status().unwrap().success());
        let ino = std::fs::metadata(&f).unwrap().ino();
        write(&f, b"new").unwrap();
        assert_ne!(std::fs::metadata(&f).unwrap().ino(), ino, "renamed over");
        assert_eq!(std::fs::read(&f).unwrap(), b"new");
        assert_eq!(xattr(&f, "org.nerd.test").as_deref(), Some(&b"kept\n"[..]));
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o640);
        FAIL.with(|c| c.set(true));
        assert!(write(&f, b"lost").is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"new");
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("a.txt")], "no temp file after a failed write");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Writes `bytes` with a time of change a second later than the file had, so a stat tells it moved.
    fn rewrite(f: &Path, bytes: &[u8]) {
        let then = std::fs::metadata(f).map(|m| m.modified().unwrap()).unwrap_or(std::time::SystemTime::now());
        std::fs::write(f, bytes).unwrap();
        std::fs::File::options().write(true).open(f).unwrap().set_modified(then + Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn a_look_reloads_a_clean_buffer_bars_an_unsaved_one_and_skips_one_saving() {
        let d = tmp("look");
        let f = d.join("a.txt");
        std::fs::write(&f, b"one\n").unwrap();
        let mut b = Buffer::open(&f).unwrap();
        assert_eq!(b.look(Pos::default()), Looked::Same);
        rewrite(&f, b"one\ntwo\n");
        assert_eq!(b.look(Pos::default()), Looked::Reloaded);
        assert_eq!((b.bytes(), b.dirty()), (b"one\ntwo\n".to_vec(), false));
        b.undo();
        assert_eq!(b.bytes(), b"one\n", "a reload is one step undo takes back");
        b.redo();
        b.edit(Pos::new(0, 0), Pos::new(0, 0), "mine ", Pos::default(), false);
        let touched = std::fs::read(&f).unwrap();
        rewrite(&f, &touched);
        assert_eq!((b.look(Pos::default()), b.bar), (Looked::Same, None), "only its times moved: no bar");
        b.saving = Some(f.clone());
        rewrite(&f, b"theirs\n");
        assert_eq!((b.look(Pos::default()), b.bar), (Looked::Same, None), "while a save runs the file is not looked at");
        b.saving = None;
        assert_eq!((b.look(Pos::default()), b.bar), (Looked::Bar, Some(Bar::Changed)));
        assert_eq!(b.bytes(), b"mine one\ntwo\n", "the unsaved text stays");
        let (now, _) = Stamp::read(&f).unwrap();
        b.rebase(now);
        assert_eq!(save(&Save { path: f.clone(), bytes: b.bytes(), base: Some(b.disk), mode: b.mode, serial: b.serial() }).map(|_| ()), Ok(()), "Keep mine: the next save writes");
        std::fs::remove_file(&f).unwrap();
        assert_eq!((b.look(Pos::default()), b.bar), (Looked::Bar, Some(Bar::Deleted)));
        let mut clean = Buffer::from_bytes(f.clone(), b"x", Stamp::default()).unwrap();
        assert_eq!(clean.look(Pos::default()), Looked::Gone, "a clean buffer of a file gone goes");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn text_taken_back_by_hand_under_the_bar_follows_the_file_again() {
        let d = tmp("look-back");
        let f = d.join("a.txt");
        std::fs::write(&f, b"one\n").unwrap();
        let mut b = Buffer::open(&f).unwrap();
        b.edit(Pos::default(), Pos::default(), "x", Pos::default(), false);
        rewrite(&f, b"theirs\n");
        assert_eq!((b.look(Pos::default()), b.bar), (Looked::Bar, Some(Bar::Changed)));
        assert_eq!(b.look(Pos::default()), Looked::Same, "unsaved, the bar stays and the file is not read again");
        b.edit(Pos::default(), Pos::new(0, 1), "", Pos::default(), false);
        assert_eq!((b.look(Pos::default()), b.bar, b.bytes()), (Looked::Reloaded, None, b"theirs\n".to_vec()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_link_is_edited_through_and_stays_a_link() {
        let d = tmp("symlink");
        let f = d.join("real.txt");
        std::fs::write(&f, b"a").unwrap();
        std::os::unix::fs::symlink(&f, d.join("link.txt")).unwrap();
        let mut b = Buffer::open(&d.join("link.txt")).unwrap();
        assert_eq!(b.path, f);
        b.edit(Pos::default(), Pos::default(), "b", Pos::default(), false);
        save(&job(&b)).unwrap();
        assert!(std::fs::symlink_metadata(d.join("link.txt")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&f).unwrap(), b"ba");
        let _ = std::fs::remove_dir_all(&d);
    }
}
