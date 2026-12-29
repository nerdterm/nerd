//! State of a single terminal on top of alacritty_terminal, which reflows on resize: the title set via OSC 0/2,
//! and the mouse modes that decide who gets a click.

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::{MIN_COLUMNS, TermMode};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{self, NamedColor};

mod bounds;
pub use bounds::describe as describe_hits;
#[cfg(test)]
pub(crate) use bounds::tests::corpus;

/// `Done` is `Idle` for a pane nobody has looked at since it finished; the mark
/// clears itself once a human has looked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Blocked,
    Done,
    Working,
    Idle,
    /// The first seconds after launch: the program hasn't shown anything yet.
    Unknown,
    /// The turn ended on an error (the hook's `StopFailure`), until the next prompt.
    Failed,
}

impl AgentState {
    pub fn mark(self) -> char {
        match self {
            Self::Blocked => '●',
            Self::Done => '✓',
            Self::Working => '●',
            Self::Idle => '○',
            Self::Unknown => '·',
            Self::Failed => '✕',
        }
    }

    /// Order for collapsing a group: the loudest state wins.
    pub fn priority(self) -> u8 {
        match self {
            Self::Failed => 5,
            Self::Blocked => 4,
            Self::Done => 3,
            Self::Working => 2,
            Self::Idle => 1,
            Self::Unknown => 0,
        }
    }

}

/// Where a wheel event goes; the rule from xterm and tmux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelRouting {
    ToChild,
    /// Alternate screen without tracking: arrow keys, same as `less`/`man`.
    Arrows { app_cursor: bool },
    Scrollback,
}

/// Keeps the title a program sets; nerd answers queries itself, so the emulator's replies are dropped.
#[derive(Clone, Default)]
struct Listener(
    std::sync::Arc<std::sync::Mutex<Option<String>>>,
    #[cfg(test)] std::sync::Arc<std::sync::Mutex<Vec<String>>>,
);

impl alacritty_terminal::event::EventListener for Listener {
    fn send_event(&self, event: alacritty_terminal::event::Event) {
        #[cfg(test)]
        self.1.lock().unwrap().push(format!("{event:?}"));
        if let alacritty_terminal::event::Event::Title(t) = event
            && let Ok(mut slot) = self.0.lock()
        {
            *slot = Some(t);
        }
    }
}

/// The last `CSI ? … h|l` in `bytes` that names `mode`: Some(true) set, Some(false) reset.
fn private_mode(bytes: &[u8], mode: &[u8]) -> Option<bool> {
    let mut found = None;
    let mut i = 0;
    while let Some(at) = bytes[i..].windows(3).position(|w| w == b"\x1b[?") {
        let start = i + at + 3;
        let len = bytes[start..].iter().take_while(|b| b.is_ascii_digit() || **b == b';').count();
        let end = start + len;
        if let Some(&f @ (b'h' | b'l')) = bytes.get(end)
            && bytes[start..end].split(|b| *b == b';').any(|p| p == mode)
        {
            found = Some(f == b'h');
        }
        i = end.max(start);
    }
    found
}

/// Whether `text` shows the entry `t`; a digit in it is the option 1-9 the cursor is on, counted only when the nearest option row above or below is one away.
// ceiling: two numbered lines the person typed have a list's shape and read as a question; matching the view's footer too is the way past.
fn shows(t: &str, text: &str) -> bool {
    let Some(i) = t.find(|c: char| c.is_ascii_digit()) else { return text.contains(t) };
    let rows: Vec<&str> = text.lines().collect();
    rows.iter().enumerate().any(|(k, row)| {
        (1..=9).any(|n| {
            row.contains(&format!("{}{n}{}", &t[..i], &t[i + 1..]))
                && [nearest_option(rows[..k].iter().rev()), nearest_option(rows[k + 1..].iter())].into_iter().flatten().any(|m| m.abs_diff(n) == 1)
        })
    })
}

// ceiling: an option whose description or label runs past 5 rows hides its list; a longer walk, bounded by the blank row, is the way past.
fn nearest_option<'a>(rows: impl Iterator<Item = &'a &'a str>) -> Option<u32> {
    rows.take(6).take_while(|r| !r.trim().is_empty()).find_map(|r| {
        // a list drawn in a box (Gemini's, Copilot's) starts its rows with the box's side
        let (n, rest) = r.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{2502}').split_once('.')?;
        if rest.is_empty() || rest.starts_with(' ') { n.parse().ok() } else { None }
    })
}

/// Whether a ground counts as dark: its luma under the middle.
pub fn dark((r, g, b): (u8, u8, u8)) -> bool {
    (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000 < 128
}

/// The report a program that set mode 2031 gets: `CSI ? 997 ; 1 n` dark, `2` light.
pub fn theme_report(dark: bool) -> Vec<u8> {
    format!("\x1b[?997;{}n", if dark { 1 } else { 2 }).into_bytes()
}

struct Size(u16, u16);

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.1 as usize
    }
    fn screen_lines(&self) -> usize {
        self.1 as usize
    }
    fn columns(&self) -> usize {
        self.0 as usize
    }
}

pub struct Term {
    term: alacritty_terminal::Term<Listener>,
    parser: ansi::Processor<bounds::NoSync>,
    filter: bounds::Filter,
    titles: bounds::Titles,
    /// The caps that fired since the last `take_hits`.
    hits: u8,
    /// The filter's output and its update marks, kept between chunks for their capacity.
    out: Vec<u8>,
    marks: Vec<(usize, bool)>,
    /// Filtered bytes ready to parse, from `at` on.
    queue: Vec<u8>,
    at: usize,
    /// A synchronized update being held, and since when; never parsed while held.
    held: Vec<u8>,
    held_since: Option<std::time::Instant>,
    /// Where in `queue` an update released at its end ends, and when its parse began.
    frame_end: Option<usize>,
    frame_started: Option<std::time::Instant>,
    /// How long the frame had been parsing when a parse last stopped inside it.
    #[cfg(test)]
    pub cut_after: Option<std::time::Duration>,
    /// Continuation bytes the last slice's cut character still needs.
    pending: u8,
    /// vte as it was before the bounds, so a test can compare the two.
    #[cfg(test)]
    legacy: Option<ansi::Processor>,
    events: Listener,
    title: Option<String>,
    last_output: std::time::Instant,
    /// Where the current run of output began: one with no gap of IDLE_AFTER.
    burst_from: std::time::Instant,
    /// The last output of a run that went on for SUSTAINED: an agent without a hook works only after one.
    sustained_at: Option<std::time::Instant>,
    started: std::time::Instant,
    /// How many lines are scrolled up from the bottom.
    pub scroll: usize,
    /// Whether a human has looked at the pane since work last finished.
    seen: bool,
    /// The previous base state, to catch the "working -> finished" transition.
    last_base: AgentState,
    /// The word from the agent's hook. If present, we trust it and don't parse the screen.
    hook: Option<AgentState>,
    /// While the hook says the agent asks: its question was on the live screen, and then left it (answered).
    asked: bool,
    answered: bool,
    /// When the asked question was first missing from the live screen; a redraw clears it within a tick or two.
    gone_since: Option<std::time::Instant>,
    blocked_text: Vec<String>,
    /// The pointer shape the program asked for with OSC 22, shown while the mouse is over its pane.
    pub pointer: Option<String>,
    /// Last change of the base state, for "most recent first"; None until the first one after launch.
    changed_at: Option<std::time::Instant>,
    /// Bumped by output and resize, which move text between rows; a search reruns only after it moves.
    edits: u64,
    /// The program asked (mode 2031) to be told when the theme turns dark or light.
    pub theme_notify: bool,
}

// How many times this thread built a screen's text for the state, SGR sequences and the whole text, so a test can count them.
#[cfg(test)]
thread_local! {
    pub static CONTENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static SGR: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How an agent's idle input prompt looks, as its manifest records it.
#[derive(Default)]
pub struct Prompt<'a> {
    pub idle: &'a [String],
    pub busy: &'a [String],
    pub placeholder: &'a [String],
    /// It draws a cursor of its own and hides the terminal's, at idle too.
    pub hides_cursor: bool,
    pub busy_at: BusyAt,
}

/// Where an agent draws the status line that says it works, so its conversation's words are not taken for it.
#[derive(serde::Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BusyAt {
    /// From BUSY_ABOVE rows above the prompt to the bottom, the input left out: a manifest that does not say.
    #[default]
    Anywhere,
    /// Below the input (Claude Code, Copilot, OpenCode).
    Below,
    /// The nearest row with text above the prompt (Codex).
    Above,
    /// The row just above the rule over the input (Gemini, Qwen).
    AboveRule,
}

/// How far above its prompt an agent draws what says it works, with room to spare: Gemini's line, 5 rows up at 40 columns, is the farthest captured.
const BUSY_ABOVE: u16 = 8;
/// A placeholder cut at a narrow pane's edge counts from this many characters: a draft that short and that alike is not one.
// ceiling: a draft typed as the first 8 or more characters of the agent's placeholder reads as an empty input; the placeholder's colour is the way past.
const PLACEHOLDER_CUT: usize = 8;
/// A busy entry cut at the pane's edge counts from this many characters (`esc…`): reading busy where it is not only waits.
const BUSY_CUT: usize = 3;
/// How many rows a status line above a rule may wrap over (Qwen's takes 3 at 40 columns).
const STATUS_ROWS: usize = 3;
/// The narrowest pane nerd types into.
const TYPED_COLS: usize = 30;

/// `s` without its blanks.
fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// A rule drawn across: `─` only.
fn rule(row: &str, cols: usize) -> bool {
    across(row, cols, "─")
}

/// A run of `chars` from the left edge over most of the row: a pasted line, drawn indented in the input, is never one.
fn across(row: &str, cols: usize, chars: &str) -> bool {
    row.chars().take_while(|c| chars.contains(*c)).count() * 4 >= cols * 3
}

/// A row that draws a box's top or bottom in column 0 or 1, or a rule across from the left edge.
fn border(row: &str, cols: usize) -> bool {
    let corner = |c: Option<char>| c.is_some_and(|c| "╭╰┌└╔╚".contains(c));
    let mut cs = row.chars();
    let first = cs.next();
    corner(first) || (first == Some(' ') && corner(cs.next())) || across(row, cols, "─━═▀▄╌")
}

/// A busy entry `b` in `row`, or cut by the pane's edge: the row ends in `…` after at least BUSY_CUT of its characters,
/// starting a word ("desc…" is not "esc…").
fn shows_busy(row: &str, b: &str) -> bool {
    let cut = row.trim_end().strip_suffix('…');
    let starts_word = |t: &str, k: usize| t.strip_suffix(&b.chars().take(k).collect::<String>()).is_some_and(|before| before.is_empty() || before.ends_with([' ', '(', '\u{b7}']));
    row.contains(b) || cut.is_some_and(|t| (BUSY_CUT..b.chars().count()).any(|k| starts_word(t, k)))
}

/// How long a silence makes a pane count as idle.
const IDLE_AFTER: std::time::Duration = std::time::Duration::from_millis(600);
/// How long after launch we don't try to determine state.
const STARTUP_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
/// How long an asked question must be gone from the screen to count as answered, not as a redraw.
const ANSWER_AFTER: std::time::Duration = std::time::Duration::from_millis(300);
/// An agent without a hook: output that goes on this long is work; a redraw or a ticking clock is not.
const SUSTAINED: std::time::Duration = std::time::Duration::from_secs(1);
/// An agent without a hook: the silence after work that makes it done, longer than its pauses between steps.
const AGENT_QUIET: std::time::Duration = std::time::Duration::from_secs(3);
// ceiling: an update over 2 MiB (vte's own limit) is drawn in parts
const HOLD_CAP: usize = 2 << 20;
/// vte's own wait for an update that does not end.
const HOLD_FOR: std::time::Duration = std::time::Duration::from_millis(150);
// ceiling: one slice of screen-sized sequences runs whole (S6: ≤ 50 ms at 600×170); a per-pane parse thread (option E) past it
pub const SLICE: usize = 512;
// ceiling: an update released at its end parses on past the round's deadline for two budgets, so it is drawn whole
const FRAME_ALLOWANCE: std::time::Duration = crate::app::PUMP_BUDGET.saturating_mul(2);
/// What an emptied queue keeps of its capacity.
const QUEUE_KEEP: usize = 64 << 10;
const MOUSE_OFF: &[u8] = b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l";

impl Term {
    pub fn new(cols: u16, rows: u16, scrollback: usize) -> Self {
        let events = Listener::default();
        let config = alacritty_terminal::term::Config { scrolling_history: scrollback, ..Default::default() };
        Self {
            term: alacritty_terminal::Term::new(config, &Size(cols.max(MIN_COLUMNS as u16), rows.max(1)), events.clone()),
            parser: ansi::Processor::new(),
            filter: Default::default(),
            titles: Default::default(),
            hits: 0,
            out: Vec::new(),
            marks: Vec::new(),
            queue: Vec::new(),
            at: 0,
            held: Vec::new(),
            held_since: None,
            frame_end: None,
            frame_started: None,
            #[cfg(test)]
            cut_after: None,
            pending: 0,
            #[cfg(test)]
            legacy: None,
            events,
            title: None,
            // Nothing printed yet: a fresh pane is not "working", or its first tick would pass for activity.
            last_output: std::time::Instant::now().checked_sub(IDLE_AFTER).unwrap_or_else(std::time::Instant::now),
            burst_from: std::time::Instant::now(),
            sustained_at: None,
            started: std::time::Instant::now(),
            scroll: 0,
            seen: true,
            last_base: AgentState::Unknown,
            hook: None,
            asked: false,
            answered: false,
            gone_since: None,
            blocked_text: Vec::new(),
            changed_at: None,
            pointer: None,
            edits: 0,
            theme_notify: false,
        }
    }

    /// Today's path without the bounds: vte with its own synchronized-update buffer straight into alacritty.
    #[cfg(test)]
    pub fn unbounded(cols: u16, rows: u16, scrollback: usize) -> Self {
        Self { legacy: Some(ansi::Processor::new()), ..Self::new(cols, rows, scrollback) }
    }

    /// Everything a program can change, links masked (nerd drops them), for comparing two Terms.
    #[cfg(test)]
    pub fn full_state(&self) -> String {
        use std::fmt::Write;
        let g = self.term.grid();
        let mut s = String::new();
        for l in -(g.history_size() as i32)..g.screen_lines() as i32 {
            for c in 0..g.columns() {
                let mut cell = g[Line(l)][Column(c)].clone();
                cell.set_hyperlink(None);
                write!(s, "{cell:?}|").unwrap();
            }
            s.push('\n');
        }
        let c = &g.cursor;
        let style = self.term.cursor_style();
        writeln!(s, "mode {:?} cursor {:?} wrap {} style {style:?} title {:?} view {:?}", self.term.mode().bits(), c.point, c.input_needs_wrap, self.title, (g.display_offset(), g.history_size())).unwrap();
        for i in 0..alacritty_terminal::term::color::COUNT {
            write!(s, "{:?},", self.term.colors()[i]).unwrap();
        }
        writeln!(s, "\nevents {:?}", self.events.1.lock().unwrap()).unwrap();
        s
    }

    /// The end of a test's stream: an update still open is parsed, on either path.
    #[cfg(test)]
    pub fn finish(&mut self) {
        if let Some(legacy) = self.legacy.as_mut() {
            legacy.stop_sync(&mut self.term);
            self.after_slice();
        } else {
            self.release_hold();
            self.parse(None);
        }
    }

    #[cfg(test)]
    pub fn holding(&self) -> bool {
        self.held_since.is_some()
    }

    #[cfg(test)]
    pub fn queued_len(&self) -> usize {
        self.queue.len() - self.at
    }

    /// `take` and `parse` at once, for a test that feeds and reads.
    #[cfg(test)]
    pub fn feed(&mut self, bytes: &[u8]) {
        self.take(bytes);
        self.parse(None);
    }

    /// A chunk of output in: what its raw bytes ask of nerd itself, then filtered into the queue or the hold.
    pub fn take(&mut self, bytes: &[u8]) {
        debug_assert!(self.queue[self.at..].is_empty(), "a chunk is taken only once the last one is parsed");
        if let Some(p) = crate::pointer::requested(bytes) {
            self.pointer = p;
        }
        if let Some(on) = private_mode(bytes, b"2031") {
            self.theme_notify = on;
        }
        let now = std::time::Instant::now();
        self.enqueue(bytes, now);
        if self.last_output.elapsed() >= IDLE_AFTER {
            self.burst_from = now;
        }
        if now.duration_since(self.burst_from) >= SUSTAINED {
            self.sustained_at = Some(now);
        }
        self.last_output = now;
    }

    /// Old text put back after a restart: drawn, but not output, so it is neither activity nor "done".
    pub fn replay(&mut self, bytes: &[u8]) {
        self.enqueue(bytes, std::time::Instant::now());
        self.parse(None);
    }

    /// Filtered bytes go to the hold while an update is open and to the queue otherwise, in the order written.
    fn enqueue(&mut self, bytes: &[u8], now: std::time::Instant) {
        #[cfg(test)]
        if self.legacy.is_some() {
            self.queue.extend_from_slice(bytes);
            return;
        }
        let (mut out, mut marks) = (std::mem::take(&mut self.out), std::mem::take(&mut self.marks));
        out.clear();
        marks.clear();
        let cols = self.term.columns() as u16;
        if self.held_since.is_none() {
            // Straight into the queue; only what follows the first mark is sorted below.
            self.filter.pass(bytes, cols, &mut self.hits, &mut self.queue, &mut marks);
            let Some(&(first, _)) = marks.first() else {
                (self.out, self.marks) = (out, marks);
                return;
            };
            out.extend_from_slice(&self.queue[first..]);
            self.queue.truncate(first);
            marks.iter_mut().for_each(|m| m.0 -= first);
        } else {
            self.filter.pass(bytes, cols, &mut self.hits, &mut out, &mut marks);
        }
        let mut from = 0;
        for (to, begin) in marks.iter().map(|&(o, b)| (o, Some(b))).chain([(out.len(), None)]) {
            let piece = &out[from..to];
            from = to;
            if self.held_since.is_some() && self.held.len() + piece.len() > HOLD_CAP {
                self.release(false);
            }
            if self.held_since.is_some() { &mut self.held } else { &mut self.queue }.extend_from_slice(piece);
            match begin {
                Some(true) if self.held_since.is_none() => self.held_since = Some(now),
                Some(false) if self.held_since.is_some() => self.release(true),
                _ => {}
            }
        }
        (self.out, self.marks) = (out, marks);
    }

    /// The held update joins the queue behind what is already there; `frame`: it ended, so it may be drawn whole.
    fn release(&mut self, frame: bool) {
        if self.queue[self.at..].is_empty() {
            self.queue.clear();
            self.at = 0;
            std::mem::swap(&mut self.queue, &mut self.held);
        } else {
            self.queue.extend_from_slice(&self.held);
            self.held.clear();
        }
        self.held.shrink_to(QUEUE_KEEP);
        self.held_since = None;
        if frame {
            if self.frame_end.is_none() {
                self.frame_started = None;
            }
            self.frame_end = Some(self.queue.len());
        }
    }

    /// An open update goes to the queue as it is: its program left, or nerd is about to read the screen.
    pub fn release_hold(&mut self) {
        if self.held_since.is_some() {
            self.release(false);
        }
    }

    /// An update open for HOLD_FOR is drawn as it is, as vte would; true when one was.
    pub fn release_stale(&mut self, now: std::time::Instant) -> bool {
        let stale = self.held_since.is_some_and(|t| now >= t + HOLD_FOR);
        if stale {
            self.release(false);
        }
        stale
    }

    /// Whether filtered bytes wait to be parsed.
    pub fn queued(&self) -> bool {
        self.at < self.queue.len()
    }

    /// The caps that fired since the last call, as `describe_hits` names them.
    pub fn take_hits(&mut self) -> u8 {
        std::mem::take(&mut self.hits)
    }

    /// Feeds the queue to vte in slices of SLICE, stopping between them once `deadline` passed; true when it is empty.
    pub fn parse(&mut self, deadline: Option<std::time::Instant>) -> bool {
        self.parse_in(deadline, SLICE)
    }

    fn parse_in(&mut self, deadline: Option<std::time::Instant>, slice: usize) -> bool {
        #[cfg(test)]
        if let Some(legacy) = self.legacy.as_mut() {
            legacy.advance(&mut self.term, &self.queue[self.at..]);
            self.queue.clear();
            self.at = 0;
            self.after_slice();
            return true;
        }
        while self.at < self.queue.len() {
            if self.frame_end.is_some_and(|e| self.at < e) && self.frame_started.is_none() {
                self.frame_started = Some(std::time::Instant::now());
            }
            let start = self.at;
            let cont = |b: &u8| (0x80..0xc0).contains(b);
            // vte 0.15 lib.rs:687-701 drops what follows a character completed across two calls: a slice never ends
            // inside one, and the rest of one cut at the queue's end goes to vte alone.
            let end = if self.pending > 0 && cont(&self.queue[start]) {
                start + self.queue[start..].iter().take(self.pending as usize).take_while(|b| cont(b)).count()
            } else {
                let mut end = (start + slice).min(self.queue.len());
                while end < self.queue.len() && end < start + slice + 3 && cont(&self.queue[end]) {
                    end += 1;
                }
                end
            };
            let mut guard = bounds::Guard { term: &mut self.term, titles: &mut self.titles, hits: &mut self.hits };
            self.parser.advance(&mut guard, &self.queue[start..end]);
            self.pending = bounds::pending(&self.queue[start..end], self.pending);
            self.at = end;
            self.after_slice();
            if self.frame_end.is_some_and(|e| self.at >= e) {
                (self.frame_end, self.frame_started) = (None, None);
            }
            let deadline = match (deadline, self.frame_started) {
                (Some(d), Some(f)) => Some(d.max(f + FRAME_ALLOWANCE)),
                (d, _) => d,
            };
            if self.at < self.queue.len() && deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                #[cfg(test)]
                {
                    self.cut_after = self.frame_started.map(|f| f.elapsed());
                }
                return false;
            }
        }
        self.queue.clear();
        self.queue.shrink_to(QUEUE_KEEP);
        self.at = 0;
        true
    }

    fn after_slice(&mut self) {
        self.edits += 1;
        if let Ok(mut slot) = self.events.0.lock()
            && let Some(t) = slot.take()
        {
            self.title = Some(t);
        }
        // New output keeps a scrolled view where it was, which moves the offset.
        self.scroll = self.term.grid().display_offset();
    }

    /// What is queued or held goes unparsed: the program it came from is gone.
    pub fn discard(&mut self) {
        self.queue.clear();
        self.at = 0;
        self.held.clear();
        (self.held_since, self.frame_end, self.frame_started) = (None, None, None);
    }

    /// Rewraps the text to the new width, the way a terminal window does.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(Size(cols.max(MIN_COLUMNS as u16), rows.max(1)));
        self.scroll = self.term.grid().display_offset();
        self.edits += 1;
    }

    pub fn edits(&self) -> u64 {
        self.edits
    }

    /// Lines scrolled back, lines still above the view, and whether the alternate screen is up.
    pub fn history(&mut self) -> (usize, usize, bool) {
        let g = self.term.grid();
        let offset = g.display_offset();
        (offset, g.history_size() - offset, self.term.mode().contains(TermMode::ALT_SCREEN))
    }

    pub fn screen(&self) -> Screen<'_> {
        Screen(&self.term)
    }

    /// Every row, history first, as drawn: a wrapped line is several rows.
    pub fn all_lines(&mut self) -> Vec<String> {
        #[cfg(test)]
        LINES.with(|c| c.set(c.get() + 1));
        let g = self.term.grid();
        (-(g.history_size() as i32)..g.screen_lines() as i32)
            .map(|l| {
                let mut s = row_text(&self.term, Line(l)).0;
                s.truncate(s.trim_end().len());
                s
            })
            .collect()
    }

    /// One row as `all_lines` gives it, by its place from the top of the live screen (history is negative).
    pub fn line(&self, row: isize) -> Option<String> {
        let g = self.term.grid();
        (-(g.history_size() as isize)..g.screen_lines() as isize).contains(&row).then(|| row_text(&self.term, Line(row as i32)).0)
    }

    /// Lines as written: wrapped rows joined, so a narrower or wider terminal wraps them again.
    fn logical_lines(&self, styled: bool) -> Vec<Vec<u8>> {
        let g = self.term.grid();
        let mut out = Vec::new();
        let mut line = Vec::new();
        for l in -(g.history_size() as i32)..g.screen_lines() as i32 {
            let (text, wrapped) = if styled { row_styled(&self.term, Line(l)) } else { row_text(&self.term, Line(l)) };
            line.extend_from_slice(if wrapped { text.as_bytes() } else { text.trim_end().as_bytes() });
            if !wrapped {
                out.push(std::mem::take(&mut line));
            }
        }
        if !line.is_empty() {
            out.push(line);
        }
        out
    }

    /// Every line with its colors, then the cursor and input modes, as escape sequences any build can replay.
    /// On the alternate screen, only that screen crosses over.
    pub fn dump(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        if alt {
            out.extend_from_slice(b"\x1b[?1049h\x1b[H\x1b[2J");
            for l in 0..self.term.grid().screen_lines() {
                out.extend(format!("\x1b[{};1H", l + 1).into_bytes());
                out.extend(row_styled(&self.term, Line(l as i32)).0.into_bytes());
            }
        } else {
            let lines = self.logical_lines(true);
            let n = lines.len();
            for (i, l) in lines.into_iter().enumerate() {
                out.extend(l);
                if i + 1 < n {
                    out.extend_from_slice(b"\r\n");
                }
            }
        }
        let c = self.term.grid().cursor.point;
        out.extend(format!("\x1b[m\x1b[{};{}H", c.line.0 + 1, c.column.0 + 1).into_bytes());
        let pen = sgr(&self.term.grid().cursor.template);
        if pen != "\x1b[0m" {
            out.extend(pen.into_bytes());
        }
        let mode = *self.term.mode();
        for (m, seq) in [
            (TermMode::APP_CURSOR, "\x1b[?1h"),
            (TermMode::APP_KEYPAD, "\x1b="),
            (TermMode::BRACKETED_PASTE, "\x1b[?2004h"),
            (TermMode::MOUSE_REPORT_CLICK, "\x1b[?1000h"),
            (TermMode::MOUSE_DRAG, "\x1b[?1002h"),
            (TermMode::MOUSE_MOTION, "\x1b[?1003h"),
            (TermMode::UTF8_MOUSE, "\x1b[?1005h"),
            (TermMode::SGR_MOUSE, "\x1b[?1006h"),
        ] {
            if mode.contains(m) {
                out.extend_from_slice(seq.as_bytes());
            }
        }
        if !mode.contains(TermMode::SHOW_CURSOR) {
            out.extend_from_slice(b"\x1b[?25l");
        }
        out
    }

    /// Plain lines only (no modes, cursor or colors), oldest history dropped until
    /// it fits `cap`; the process is gone, so the visible screen is history too.
    pub fn text(&mut self, cap: usize) -> Vec<u8> {
        let mut lines: Vec<String> = self.logical_lines(false).into_iter().map(|l| String::from_utf8_lossy(&l).into_owned()).collect();
        while lines.last().is_some_and(|l| l.trim_end().is_empty()) {
            lines.pop();
        }
        // Count from the end so the last lines always survive the cap.
        let mut start = lines.len();
        let mut total = 0;
        while start > 0 {
            let n = lines[start - 1].trim_end().len() + 2;
            if total + n > cap && start < lines.len() {
                break;
            }
            total += n;
            start -= 1;
        }
        let mut out = Vec::with_capacity(total);
        for l in &lines[start..] {
            out.extend_from_slice(l.trim_end().as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out
    }

    /// The counterpart of `dump`: a fresh terminal takes the old one's place.
    pub fn restore(&mut self, dump: &[u8], scroll: usize) {
        self.replay(dump);
        self.term.scroll_display(Scroll::Delta(scroll.min(i32::MAX as usize) as i32));
        self.scroll = self.term.grid().display_offset();
    }

    /// The title the process set on itself.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The name without a leading state marker icon.
    pub fn clean_title(&self) -> Option<&str> {
        // Strips exactly one leading character, or "(draft) x" and "~/project" would lose theirs.
        self.title().map(|t| {
            let t = t.trim_start();
            match t.chars().next() {
                Some(c) if !c.is_alphanumeric() && !matches!(c, '[' | '/' | '~' | '(' | '.' | '_') => t[c.len_utf8()..].trim(),
                _ => t,
            }
        })
    }

    /// Screen text that means the pane's agent asks the human; none for a pane without an agent.
    pub fn set_blocked_text(&mut self, text: Vec<String>) {
        self.blocked_text = text;
        // Another program is in front: what the last one printed is not its work.
        self.sustained_at = None;
    }

    pub fn set_hook_state(&mut self, s: Option<AgentState>) {
        if s != self.hook {
            (self.asked, self.answered, self.gone_since) = (false, false, None);
        }
        self.hook = s;
    }

    /// Whether `text` shows the agent's question; a "❯ 1." row matches whichever option of a list the cursor is on.
    fn asks(&self, text: &str) -> bool {
        self.blocked_text.iter().any(|t| shows(t, text))
    }

    /// Whether the live screen shows one of the question's numbered choices ("❯ 1."), whatever the hook says:
    /// a carriage return typed now would answer it.
    pub fn shows_question(&self) -> bool {
        let numbered = || self.blocked_text.iter().filter(|t| t.contains(|c: char| c.is_ascii_digit()));
        numbered().next().is_some() && {
            let live = self.screen().live_contents();
            numbered().any(|t| shows(t, &live))
        }
    }

    /// The row of the agent's idle input prompt, shown empty on the live screen: the nearest row from the cursor's up to a
    /// blank one starts with an `idle` entry, nothing but dim text or a placeholder follows it up to the cursor, the cursor
    /// is shown unless the agent hides it, and no `busy` entry shows around the prompt. A question takes the cursor away.
    // ceiling: a prompt at a column that moves with the width (OpenCode's start screen) never matches; an entry matched after leading blanks is the way past.
    pub fn idle_prompt(&self, p: &Prompt) -> Option<u16> {
        let (cursor, _) = self.screen().cursor_position();
        let (row, len) = self.prompt_mark(p, cursor, cursor + 1, false)?;
        let typed: String = (row..=cursor).flat_map(|r| self.cells(r).into_iter().skip(if r == row { len } else { 0 })).filter(|c| !c.1).map(|c| c.0).collect();
        let typed = squash(&typed);
        let empty = typed.is_empty() || p.placeholder.iter().any(|x| self.placeholder(&squash(x), typed.clone(), cursor));
        (empty && !self.busy(p, row, row, cursor)).then_some(row)
    }

    /// The agent's prompt is on the live screen, a draft in it or not, with no question: Some(true) while its status line says it works.
    pub fn prompt_busy(&self, p: &Prompt) -> Option<bool> {
        let (cursor, _) = self.screen().cursor_position();
        // a draft of several paragraphs has blank rows; the rule over an input that has one ends the walk
        let ruled = matches!(p.busy_at, BusyAt::Below | BusyAt::AboveRule);
        let (row, _) = self.prompt_mark(p, cursor, cursor + 1, ruled)?;
        (!self.shows_question()).then(|| self.busy(p, row, row, cursor))
    }

    /// Whether a key that stops a turn has one to stop: the agent has a hook, and the screen shows it at work or asking.
    /// Not by the hook's word: Claude Code reports a question seconds after it drew it, and none once it is answered.
    pub fn stoppable(&self, p: &Prompt) -> bool {
        self.hook.is_some() && (self.prompt_busy(p) == Some(true) || self.asks(&self.screen().live_contents()))
    }

    /// Whether the agent is back at its prompt with nothing at work.
    pub fn at_rest(&self, p: &Prompt) -> bool {
        self.prompt_busy(p) == Some(false)
    }

    /// Whether `typed`, blanks left out, is the placeholder `x`: whole, wrapped onto the rows below the cursor, or cut at
    /// the pane's edge (a `…` after it) once it is long enough not to pass for a short draft.
    fn placeholder(&self, x: &str, mut typed: String, cursor: u16) -> bool {
        let rows = self.term.grid().screen_lines() as u16;
        for r in cursor + 1..rows {
            let next = squash(&row_text(&self.term, Line(r as i32)).0);
            let more = format!("{typed}{next}");
            if typed == x || next.is_empty() || !x.starts_with(more.trim_end_matches('…')) {
                break;
            }
            typed = more;
        }
        let t = typed.trim_end_matches('…');
        t == x || (t.chars().count() >= PLACEHOLDER_CUT && x.starts_with(t))
    }

    /// After a paste of up to `span` rows into the prompt that was at `row`: the prompt is still there. The pasted text
    /// cannot change the answer: its blank rows are walked over, and the rows it can take are left out of the busy search.
    pub fn kept_prompt(&self, p: &Prompt, row: u16, span: u16) -> bool {
        let (cursor, _) = self.screen().cursor_position();
        self.prompt_mark(p, cursor, span + 1, true)
            .is_some_and(|(r, _)| r <= row + span && r + span >= row && cursor <= r + span && !self.busy(p, r, r.min(row.saturating_sub(span)), cursor))
    }

    /// Whether `tail`, blanks left out, ends at the cursor: on its row before it, wrapped from up to two rows above.
    pub fn ends_at_cursor(&self, tail: &str) -> bool {
        let (row, col) = self.screen().cursor_position();
        let cells = &self.term.grid()[Line(row as i32)];
        let before: String = cells[..].iter().take(col as usize).filter(|c| !c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)).map(ch).collect();
        let above: String = (row.saturating_sub(2)..row).map(|r| row_text(&self.term, Line(r as i32)).0).collect();
        !tail.is_empty() && squash(&(above + &before)).ends_with(tail)
    }

    /// The nearest row from `from` up, at most `limit` rows, that starts with an `idle` entry, and the entry's length in
    /// cells; `through_blank` walks past blank rows. None while the cursor is hidden, unless the agent always hides it.
    fn prompt_mark(&self, p: &Prompt, from: u16, limit: u16, through_blank: bool) -> Option<(u16, usize)> {
        let cols = self.term.grid().columns();
        // ceiling: a pane narrower than TYPED_COLS is never typed into, for a status line cut there may lose its busy words; captures at those widths are the way past.
        if cols < TYPED_COLS || (!p.hides_cursor && self.screen().hide_cursor()) {
            return None;
        }
        for r in (0..=from).rev().take(limit as usize) {
            let t = row_text(&self.term, Line(r as i32)).0;
            // a box or a rule ends the input: an older prompt row above it is history
            if (!through_blank && t.trim().is_empty()) || border(&t, cols) {
                return None;
            }
            if let Some(i) = p.idle.iter().find(|i| t.starts_with(i.as_str())) {
                return Some((r, i.chars().count()));
            }
        }
        None
    }

    /// A `busy` entry on the row where the agent draws its status (`busy_at`): conversation text holding the same words is not that row.
    // ceiling: the agent's own last line above its input (`above`, `above_rule`), or any of its words near the prompt (no `busy_at`), holding a busy entry reads as busy until more is printed.
    // ceiling: the status line is read where the captured version draws it (Claude Code 2.1.330 below the input, Codex 0.167.0 the nearest row above); a version that draws it elsewhere, or Codex's queued input between status and prompt, leaves only the agent's state to say it works; captures of that version are the way past.
    /// `mark` is the prompt's row; `top..=cursor` the rows the input may take, a paste's too.
    fn busy(&self, p: &Prompt, mark: u16, top: u16, cursor: u16) -> bool {
        let (rows, cols) = (self.term.grid().screen_lines() as u16, self.term.grid().columns());
        let text = |r: u16| row_text(&self.term, Line(r as i32)).0;
        // the rows a status line takes, joined where it wraps
        let holds = |rs: Vec<u16>| {
            let joined = rs.iter().map(|r| text(*r).trim().to_string()).collect::<Vec<_>>().join(" ");
            p.busy.iter().any(|b| joined.contains(b.as_str()) || rs.iter().any(|r| shows_busy(&text(*r), b)))
        };
        match p.busy_at {
            BusyAt::Below => holds((cursor + 1..rows).collect()),
            BusyAt::Above => (0..mark).rev().find(|r| !text(*r).trim().is_empty()).is_some_and(|r| holds(vec![r])),
            BusyAt::AboveRule => (0..mark).rev().take(BUSY_ABOVE as usize).find(|r| rule(&text(*r), cols)).is_some_and(|rule| {
                let block: Vec<u16> = (0..rule).rev().take(STATUS_ROWS).take_while(|r| !text(*r).trim().is_empty()).collect();
                holds(block.into_iter().rev().collect())
            }),
            BusyAt::Anywhere => (top.saturating_sub(BUSY_ABOVE)..rows).filter(|r| !(top.min(mark)..=cursor).contains(r)).any(|r| holds(vec![r])),
        }
    }

    /// A live row's characters, each with whether it is drawn dim, without wide characters' second halves.
    fn cells(&self, r: u16) -> Vec<(char, bool)> {
        let row = &self.term.grid()[Line(r as i32)];
        row[..].iter().filter(|c| !c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)).map(|c| (ch(c), c.flags.contains(Flags::DIM))).collect()
    }

    /// Base state disregarding "seen": what's visible on screen and by timing.
    fn base_state(&self) -> AgentState {
        if let Some(s) = self.hook {
            return if s == AgentState::Blocked && self.answered { AgentState::Working } else { s };
        }
        // Decided from the live screen's prompt text, cheaper than tracking the protocol; built only when a rule reads it, and once.
        let text = std::cell::OnceCell::new();
        let live = || {
            text.get_or_init(|| {
                #[cfg(test)]
                CONTENTS.with(|c| c.set(c.get() + 1));
                self.screen().live_contents()
            })
        };
        if !self.blocked_text.is_empty() && self.asks(live()) {
            return AgentState::Blocked;
        }
        // blocked_text is set exactly while an agent is in front; without its hook, only sustained output is work.
        // ceiling: an animation at idle with gaps under IDLE_AFTER still counts as work; the hook is the real answer.
        if !self.blocked_text.is_empty() {
            if self.sustained_at.is_some_and(|t| t.elapsed() < AGENT_QUIET) {
                return AgentState::Working;
            }
        } else if self.last_output.elapsed() < IDLE_AFTER {
            return AgentState::Working;
        }
        if self.started.elapsed() < STARTUP_GRACE && live().trim().is_empty() {
            return AgentState::Unknown;
        }
        AgentState::Idle
    }

    /// State to display: `Idle` that hasn't been looked at yet is `Done`.
    pub fn state(&self) -> AgentState {
        match self.base_state() {
            AgentState::Idle if !self.seen => AgentState::Done,
            other => other,
        }
    }

    /// `state` as of the last `tick_state`, without reading the screen again.
    pub fn shown(&self) -> AgentState {
        match self.last_base {
            AgentState::Idle if !self.seen => AgentState::Done,
            other => other,
        }
    }

    /// Catches the moment work finished and clears the "seen" mark.
    /// Returns whether the state changed: idle comes from the clock, so the caller cannot tell by comparing.
    pub fn tick_state(&mut self) -> bool {
        // An answer sends no hook until the allowed tool ends; the question leaving the live screen is the answer.
        if self.hook == Some(AgentState::Blocked) && !self.blocked_text.is_empty() {
            let live = self.screen().live_contents();
            if self.asks(&live) {
                (self.asked, self.answered, self.gone_since) = (true, false, None);
            } else if self.asked {
                self.answered = self.gone_since.get_or_insert_with(std::time::Instant::now).elapsed() >= ANSWER_AFTER;
            }
        } else {
            (self.asked, self.answered, self.gone_since) = (false, false, None);
        }
        let base = self.base_state();
        if self.last_base == AgentState::Working && base == AgentState::Idle {
            self.seen = false;
        }
        if base != AgentState::Idle {
            self.seen = true;
        }
        // Leaving Unknown is launch, not activity: a restart would otherwise reshuffle every list.
        if base != self.last_base && self.last_base != AgentState::Unknown {
            self.changed_at = Some(std::time::Instant::now());
        }
        let changed = base != self.last_base;
        self.last_base = base;
        changed
    }

    pub fn changed_at(&self) -> Option<std::time::Instant> {
        self.changed_at
    }

    /// What an update in place carries over: time since the last change, and unseen finished work.
    pub fn activity(&self) -> (Option<std::time::Duration>, bool) {
        (self.changed_at.map(|t| t.elapsed()), !self.seen)
    }

    /// The counterpart of `activity`, in the new process.
    pub fn carry(&mut self, since: Option<std::time::Duration>, unseen: bool) {
        self.changed_at = since.and_then(|d| std::time::Instant::now().checked_sub(d));
        self.seen = !unseen;
    }

    /// A human looked at the pane, "done" no longer needs to be highlighted.
    pub fn mark_seen(&mut self) {
        self.seen = true;
    }

    /// Answers DA/DSR/CPR queries, and OSC 10/11 with the theme's text and ground: without them programs
    /// wait out timeouts (Claude Code sends `ESC[?6n` every frame) or guess the background dark.
    /// ceiling: a query split across a chunk boundary goes unseen, rare with 64K reads.
    pub fn answers(&self, bytes: &[u8], fg: (u8, u8, u8), bg: (u8, u8, u8)) -> Vec<u8> {
        let (row, col) = self.screen().cursor_position();
        let mut out = Vec::new();
        // xterm's form, ended the way the question was: BEL or ST
        for (code, (r, g, b)) in [(b'0', fg), (b'1', bg)] {
            let q = [0x1b, b']', b'1', code, b';', b'?'];
            let mut from = 0;
            while let Some(at) = bytes[from..].windows(q.len()).position(|w| w == q) {
                let end = from + at + q.len();
                let st = bytes.get(end) == Some(&0x1b);
                out.extend(format!("\x1b]1{};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}", code as char).into_bytes());
                out.extend_from_slice(if st { b"\x1b\\" } else { b"\x07" });
                from = end;
            }
        }
        let mut i = 0;
        while let Some(at) = bytes[i..].windows(2).position(|w| w == b"\x1b[") {
            let rest = &bytes[i + at + 2..];
            let n = if rest.starts_with(b"c") || rest.starts_with(b"0c") {
                out.extend_from_slice(b"\x1b[?1;2c"); // VT100 with color, like Terminal.app
                1
            } else if rest.starts_with(b"5n") {
                // "terminal OK": nvim sends it behind OSC 11 and waits 100 ms for it, else says E1568
                out.extend_from_slice(b"\x1b[0n");
                2
            } else if rest.starts_with(b"6n") {
                out.extend(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
                2
            } else if rest.starts_with(b"?6n") {
                out.extend(format!("\x1b[?{};{}R", row + 1, col + 1).into_bytes());
                3
            } else if rest.starts_with(b"?996n") {
                out.extend(theme_report(dark(bg)));
                5
            } else if rest.starts_with(b"?2031$p") {
                out.extend(format!("\x1b[?2031;{}$y", if self.theme_notify { 1 } else { 2 }).into_bytes());
                7
            } else {
                0
            };
            i += at + 2 + n;
        }
        out
    }

    /// Mouse reporting off, as `reset` would turn it: for a program that left it on.
    /// While an update is held these bytes join it, keeping their place in the stream.
    pub fn mouse_off(&mut self) {
        debug_assert!(self.queue[self.at..].is_empty(), "nerd's bytes go after the program's");
        self.replay(MOUSE_OFF);
    }

    /// Input and screen modes as a fresh terminal has them, text kept: for the next program in a pane, once the
    /// last one is killed. Its unparsed output goes; the reset begins with ESC, where vte and the filter agree again.
    /// The scroll region is reset between a cursor save and restore: `CSI r` moves the cursor home.
    pub fn modes_off(&mut self) {
        self.discard();
        self.mouse_off();
        self.replay(b"\x1b[?1049l\x1b7\x1b[r\x1b8\x1b[?1l\x1b>\x1b[?2004l\x1b[?1004l\x1b[?6l\x1b[4l\x1b(B\x1b[?25h\x1b[?7h\x1b[m");
        self.theme_notify = false;
        self.pointer = None;
    }

    /// Whether the program inside the pane is requesting mouse events.
    pub fn wants_mouse(&self) -> bool {
        self.screen().mouse_protocol_mode() != MouseProtocolMode::None
    }

    pub fn wheel_routing(&self) -> WheelRouting {
        if self.wants_mouse() {
            WheelRouting::ToChild
        } else if self.screen().alternate_screen() {
            WheelRouting::Arrows { app_cursor: self.screen().app_cursor() }
        } else {
            WheelRouting::Scrollback
        }
    }

    /// Scrolls our own scrollback. Returns whether anything changed.
    pub fn scroll_by(&mut self, lines: isize) -> bool {
        let before = self.scroll;
        let offset = self.term.grid().display_offset() as isize;
        let next = (self.scroll as isize - lines).max(0);
        self.term.scroll_display(Scroll::Delta((next - offset) as i32));
        // The emulator clamps to history length; our counter must match or an overshoot
        // makes scrolling back down stay silent until it catches up.
        self.scroll = self.term.grid().display_offset();
        self.scroll != before
    }
}

/// A row's text without wide characters' second halves, and whether it wraps into the next.
fn row_text(term: &alacritty_terminal::Term<Listener>, line: Line) -> (String, bool) {
    let row = &term.grid()[line];
    let mut s = String::with_capacity(row.len());
    for cell in &row[..] {
        if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        s.push(ch(cell));
        s.extend(cell.zerowidth().into_iter().flatten());
    }
    (s, row.last().is_some_and(|c| c.flags.contains(Flags::WRAPLINE)))
}

/// The same with SGR sequences, trailing plain blanks dropped unless the row wraps.
fn row_styled(term: &alacritty_terminal::Term<Listener>, line: Line) -> (String, bool) {
    let row = &term.grid()[line];
    let wrapped = row.last().is_some_and(|c| c.flags.contains(Flags::WRAPLINE));
    let plain = |c: &alacritty_terminal::term::cell::Cell| ch(c) == ' ' && c.bg == ansi::Color::Named(NamedColor::Background) && !c.flags.intersects(Flags::INVERSE | Flags::ALL_UNDERLINES | Flags::STRIKEOUT);
    let end = if wrapped { row.len() } else { row[..].iter().rposition(|c| !plain(c)).map_or(0, |i| i + 1) };
    let mut s = String::new();
    let mut pen = String::new();
    let mut last = None;
    for cell in &row[..Column(end)] {
        if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        let style = Some((cell.fg, cell.bg, cell.flags & STYLE));
        if style != last {
            last = style;
            let sgr = sgr(cell);
            if sgr != pen {
                s.push_str(&sgr);
                pen = sgr;
            }
        }
        s.push(ch(cell));
        s.extend(cell.zerowidth().into_iter().flatten());
    }
    if !pen.is_empty() && pen != "\x1b[0m" {
        s.push_str("\x1b[0m");
    }
    (s, wrapped)
}

/// The flags `sgr` writes.
const STYLE: Flags = Flags::BOLD.union(Flags::DIM).union(Flags::ITALIC).union(Flags::ALL_UNDERLINES).union(Flags::INVERSE).union(Flags::HIDDEN).union(Flags::STRIKEOUT);

/// A tab leaves '\t' in its cell; it reads as the blank it is.
fn ch(cell: &alacritty_terminal::term::cell::Cell) -> char {
    if cell.c == '\t' { ' ' } else { cell.c }
}

fn sgr(cell: &alacritty_terminal::term::cell::Cell) -> String {
    #[cfg(test)]
    SGR.with(|c| c.set(c.get() + 1));
    let mut p = vec!["0".to_string()];
    for (f, n) in [(Flags::BOLD, "1"), (Flags::DIM, "2"), (Flags::ITALIC, "3"), (Flags::ALL_UNDERLINES, "4"), (Flags::INVERSE, "7"), (Flags::HIDDEN, "8"), (Flags::STRIKEOUT, "9")] {
            if cell.flags.intersects(f) {
                p.push(n.into());
            }
    }
    for (color, base) in [(cell.fg, 30), (cell.bg, 40)] {
        match Color::from(color) {
            Color::Default => {}
            Color::Idx(i) if i < 8 => p.push((base + i as u16).to_string()),
            Color::Idx(i) if i < 16 => p.push((base + 60 + i as u16 - 8).to_string()),
            Color::Idx(i) => p.push(format!("{};5;{i}", base + 8)),
            Color::Rgb(r, g, b) => p.push(format!("{};2;{r};{g};{b}", base + 8)),
        }
    }
    format!("\x1b[{}m", p.join(";"))
}

/// A color as nerd's theme sees it: the terminal's default, one of 256, or exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

impl From<ansi::Color> for Color {
    fn from(c: ansi::Color) -> Self {
        match c {
            ansi::Color::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
            ansi::Color::Indexed(i) => Color::Idx(i),
            ansi::Color::Named(n) => match n as usize {
                i @ 0..=15 => Color::Idx(i as u8),
                _ => match n {
                    NamedColor::DimBlack => Color::Idx(0),
                    NamedColor::DimRed => Color::Idx(1),
                    NamedColor::DimGreen => Color::Idx(2),
                    NamedColor::DimYellow => Color::Idx(3),
                    NamedColor::DimBlue => Color::Idx(4),
                    NamedColor::DimMagenta => Color::Idx(5),
                    NamedColor::DimCyan => Color::Idx(6),
                    NamedColor::DimWhite => Color::Idx(7),
                    _ => Color::Default,
                },
            },
        }
    }
}

/// Which mouse events the program asked for: 1000, 1002 or 1003.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseProtocolMode {
    None,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

/// How mouse events are written to the program: X10 bytes, UTF-8 (1005) or SGR (1006).
// X10 and UTF-8 are encoded but never chosen: see mouse::CHILD_ENCODING.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseProtocolEncoding {
    Default,
    Utf8,
    Sgr,
}

/// The visible rows, following the scrolled view.
#[derive(Clone, Copy)]
pub struct Screen<'a>(&'a alacritty_terminal::Term<Listener>);

impl Screen<'_> {
    /// Rows and columns.
    pub fn size(&self) -> (u16, u16) {
        let g = self.0.grid();
        (g.screen_lines() as u16, g.columns() as u16)
    }

    /// The cell `row` rows down the view: with the view scrolled back, a history row.
    pub fn cell(&self, row: u16, col: u16) -> Option<Cell> {
        let g = self.0.grid();
        if row as usize >= g.screen_lines() || col as usize >= g.columns() {
            return None;
        }
        let c = &g[Line(row as i32 - g.display_offset() as i32)][Column(col as usize)];
        let mut text = if ch(c) == ' ' { String::new() } else { c.c.to_string() };
        text.extend(c.zerowidth().into_iter().flatten());
        Some(Cell { text, fg: c.fg.into(), bg: c.bg.into(), flags: c.flags })
    }

    /// The visible text: rows joined by newlines, a wrapped row joined to the next, trailing blanks dropped.
    #[cfg(test)]
    pub fn contents(&self) -> String {
        self.text_from(-(self.0.grid().display_offset() as i32))
    }

    /// The live screen's text, whatever part of history is scrolled into view.
    pub fn live_contents(&self) -> String {
        self.text_from(0)
    }

    fn text_from(&self, top: i32) -> String {
        let g = self.0.grid();
        let mut out = String::new();
        for l in top..top + g.screen_lines() as i32 {
            let (text, wrapped) = row_text(self.0, Line(l));
            if wrapped {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                out.push('\n');
            }
        }
        out.trim_end().to_string()
    }

    /// Row and column of the cursor on the live screen.
    pub fn cursor_position(&self) -> (u16, u16) {
        let p = self.0.grid().cursor.point;
        (p.line.0.max(0) as u16, p.column.0 as u16)
    }

    pub fn hide_cursor(&self) -> bool {
        !self.0.mode().contains(TermMode::SHOW_CURSOR)
    }

    pub fn alternate_screen(&self) -> bool {
        self.0.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn app_cursor(&self) -> bool {
        self.0.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.0.mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn mouse_protocol_mode(&self) -> MouseProtocolMode {
        let m = self.0.mode();
        if m.contains(TermMode::MOUSE_MOTION) {
            MouseProtocolMode::AnyMotion
        } else if m.contains(TermMode::MOUSE_DRAG) {
            MouseProtocolMode::ButtonMotion
        } else if m.contains(TermMode::MOUSE_REPORT_CLICK) {
            MouseProtocolMode::PressRelease
        } else {
            MouseProtocolMode::None
        }
    }
}

/// One grid cell, copied out: its text (empty when blank), colors and attributes.
#[derive(Clone)]
pub struct Cell {
    text: String,
    fg: Color,
    bg: Color,
    flags: Flags,
}

impl Cell {
    pub fn contents(&self) -> &str {
        &self.text
    }
    pub fn has_contents(&self) -> bool {
        !self.text.is_empty()
    }
    pub fn fgcolor(&self) -> Color {
        self.fg
    }
    pub fn bgcolor(&self) -> Color {
        self.bg
    }
    pub fn bold(&self) -> bool {
        self.flags.contains(Flags::BOLD)
    }
    pub fn dim(&self) -> bool {
        self.flags.contains(Flags::DIM)
    }
    pub fn italic(&self) -> bool {
        self.flags.contains(Flags::ITALIC)
    }
    pub fn underline(&self) -> bool {
        self.flags.intersects(Flags::ALL_UNDERLINES)
    }
    pub fn inverse(&self) -> bool {
        self.flags.contains(Flags::INVERSE)
    }
    pub fn is_wide(&self) -> bool {
        self.flags.contains(Flags::WIDE_CHAR)
    }
    /// The second half of a wide character, or the gap left before one that wrapped.
    pub fn is_wide_continuation(&self) -> bool {
        self.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn modes_off_leaves_a_fresh_terminal_with_the_text_kept() {
        use alacritty_terminal::term::TermMode;
        let mut t = super::Term::new(20, 6, 100);
        // Everything a TUI killed mid-redraw can leave behind: input modes, a scroll region, origin and insert modes, line drawing.
        t.feed(b"kept\r\n\x1b[?1003h\x1b[?1006h\x1b[?2004h\x1b[?1h\x1b[?25l\x1b[2;4r\x1b[?6h\x1b[4h\x1b(0\x1b[31m");
        assert!(t.wants_mouse() && t.term.mode().contains(TermMode::ORIGIN | TermMode::INSERT));
        t.modes_off();
        let mode = *t.term.mode();
        assert!(!t.wants_mouse() && !mode.intersects(TermMode::ORIGIN | TermMode::INSERT | TermMode::BRACKETED_PASTE | TermMode::APP_CURSOR));
        assert!(mode.contains(TermMode::SHOW_CURSOR));
        t.feed(b"\x1b[6;1Hq");
        assert_eq!(t.screen().cell(5, 0).map(|c| c.contents().to_string()), Some("q".into()), "the charset is ASCII again, not line drawing");
        t.feed(b"\r\n\r\n");
        assert_eq!(t.screen().cursor_position().0, 5, "no scroll region: the cursor scrolls at the last row, not inside rows 2-4");
        assert!(t.all_lines().iter().any(|l| l.starts_with("kept")), "the text stays");
    }

    #[test]
    fn dump_and_restore_keep_history_screen_and_modes() {
        let mut t = super::Term::new(10, 3, 100);
        t.feed(b"one\r\ntwo\r\nthree\r\nfour\r\n\x1b[31mred\x1b[?1000h");
        let dump = t.dump();
        let mut u = super::Term::new(10, 3, 100);
        u.restore(&dump, 0);
        assert_eq!(u.screen().contents(), t.screen().contents(), "visible screen");
        assert!(u.wants_mouse(), "input modes cross over");
        assert_eq!(u.all_lines(), t.all_lines(), "history crosses over");
        assert_eq!(u.screen().cell(2, 0).map(|c| c.fgcolor()), t.screen().cell(2, 0).map(|c| c.fgcolor()), "colors on screen");

        let mut a = super::Term::new(10, 3, 0);
        a.feed(b"\x1b[?1049hALT");
        let mut b = super::Term::new(10, 3, 0);
        b.restore(&a.dump(), 0);
        assert!(b.screen().alternate_screen(), "alternate screen crosses over");
        assert!(b.screen().contents().contains("ALT"));
    }

    #[test]
    fn the_pen_a_program_set_survives_a_dump() {
        let mut t = super::Term::new(10, 3, 100);
        t.feed(b"\x1b[1;31mred");
        let mut u = super::Term::new(10, 3, 100);
        u.restore(&t.dump(), 0);
        u.feed(b"more");
        let c = u.screen().cell(0, 3).unwrap();
        assert_eq!((c.contents(), c.fgcolor(), c.bold()), ("m", super::Color::Idx(1), true), "text after the update is still red and bold");
    }

    #[test]
    fn long_combining_sequences_read_back_whole() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        let accented = "a\u{301}\u{302}\u{303}\u{304}\u{306}\u{307}\u{308}\u{30A}\u{30B}\u{30C}";
        let mut t = super::Term::new(20, 3, 100);
        t.feed(format!("{family}\r\n{accented}").as_bytes());
        let mut u = super::Term::new(20, 3, 100);
        u.restore(&t.dump(), 0);
        for (name, term) in [("original", &t), ("restored", &u)] {
            let s = term.screen();
            assert_eq!(s.contents(), format!("{family}\n{accented}"), "{name} contents");
            let row: String = (0..20).filter_map(|x| s.cell(0, x)).filter(|c| !c.is_wide_continuation()).map(|c| c.contents().to_string()).collect();
            assert_eq!(row, family, "{name} cells of the emoji");
            assert_eq!(s.cell(1, 0).unwrap().contents(), accented, "{name} cell of the accented letter");
        }
    }

    #[test]
    fn a_tab_reads_as_spaces_and_survives_a_dump() {
        let mut t = super::Term::new(40, 4, 100);
        t.feed(b"a\tb\r\n");
        assert_eq!(t.all_lines()[0], "a       b");
        assert!(!t.screen().cell(0, 1).unwrap().has_contents());
        let mut u = super::Term::new(40, 4, 100);
        u.restore(&t.dump(), 0);
        assert_eq!(u.all_lines()[0], "a       b", "b stays at column 8 after an update in place");
    }

    #[test]
    fn a_pane_resized_to_one_column_with_wide_text_returns() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut t = super::Term::new(10, 3, 10);
            t.feed("ab中文\r\n".as_bytes());
            t.resize(1, 3);
            tx.send(t.screen().size()).unwrap();
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)), Ok((3, 2)));
    }

    #[test]
    fn a_dump_writes_colours_only_when_they_change() {
        let mut t = super::Term::new(120, 10, 100);
        for _ in 0..20 {
            t.feed(&[b'x'; 120]);
            t.feed(b"\r\n");
        }
        super::SGR.with(|c| c.set(0));
        t.dump();
        assert!(super::SGR.with(|c| c.get()) <= 30, "one SGR per row, not per cell");
    }

    #[test]
    fn a_narrowed_then_widened_pane_shows_its_lines_whole() {
        let mut t = super::Term::new(80, 6, 100);
        t.feed(b"~/dev/projects/my-project main\r\n.rw-r--r--@ 21k user 20260930-123448-README.md\r\n$ ");
        t.resize(22, 6);
        let narrow = t.all_lines();
        assert!(narrow.contains(&"~/dev/projects/my-proj".to_string()) && narrow.concat().contains("~/dev/projects/my-project main"), "wrapped, not cut: {narrow:?}");
        t.feed(b"echo more");
        t.resize(80, 6);
        let rows: Vec<String> = t.all_lines().into_iter().filter(|l| !l.is_empty()).collect();
        assert_eq!(rows, ["~/dev/projects/my-project main", ".rw-r--r--@ 21k user 20260930-123448-README.md", "$ echo more"]);
    }

    #[test]
    fn a_screen_dumped_by_the_vt100_build_restores() {
        let mut t = super::Term::new(20, 5, 100);
        t.restore(include_bytes!("../tests/fixtures/dump-vt100.bin"), 0);
        let lines: Vec<String> = t.all_lines().into_iter().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines, ["one", "two", "three", "four", "five", "six", "red bold", "wide 中文 ok"]);
        let s = t.screen();
        assert_eq!(s.cursor_position(), (2, 4));
        assert_eq!(s.mouse_protocol_mode(), super::MouseProtocolMode::PressRelease);
        assert!(s.bracketed_paste());
        let red = (0..5).find_map(|r| s.cell(r, 0).filter(|c| c.contents() == "r")).expect("the red row");
        assert_eq!(red.fgcolor(), super::Color::Idx(1));
        assert!(s.cell(4, 5).is_some_and(|c| c.is_wide() && c.contents() == "中") && s.cell(4, 6).is_some_and(|c| c.is_wide_continuation()));

        let mut a = super::Term::new(20, 5, 0);
        a.restore(include_bytes!("../tests/fixtures/dump-vt100-alt.bin"), 0);
        assert!(a.screen().alternate_screen());
        assert_eq!(a.screen().cell(1, 2).map(|c| c.fgcolor()), Some(super::Color::Idx(2)));
    }

    #[test]
    fn a_dump_keeps_colors_in_history_and_its_lines_reflow_after_restore() {
        let mut t = super::Term::new(10, 3, 100);
        t.feed(b"\x1b[32mgreen\x1b[0m\r\n0123456789abcdef\r\nx\r\ny\r\nz");
        let mut u = super::Term::new(10, 3, 100);
        u.restore(&t.dump(), 0);
        assert_eq!(u.all_lines(), t.all_lines());
        u.resize(20, 3);
        assert!(u.all_lines().contains(&"0123456789abcdef".to_string()), "{:?}", u.all_lines());
        u.scroll_by(-10);
        let (offset, _, _) = u.history();
        let top = u.screen().cell(0, 0).expect("a history row");
        assert!(offset > 0 && top.contents() == "g" && top.fgcolor() == super::Color::Idx(2), "green, scrolled into view");
    }

    #[test]
    fn text_keeps_the_last_lines_under_the_cap() {
        let mut t = super::Term::new(20, 4, 50);
        for i in 0..200 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        let text = t.text(40);
        let s = String::from_utf8(text.clone()).unwrap();
        assert!(text.len() <= 40, "cap respected: {}", text.len());
        assert!(s.ends_with("line 199\r\n"), "ends with the last line: {s:?}");
        assert!(!s.ends_with("\r\n\r\n"), "no trailing blank lines: {s:?}");
        let mut u = super::Term::new(20, 4, 50);
        u.feed(&text);
        assert!(u.screen().contents().contains("line 199"));
    }

    #[test]
    fn answers_da_and_cursor_position() {
        let mut t = super::Term::new(20, 5, 0);
        t.feed(b"ab");
        let (fg, bg) = ((0x1e, 0x20, 0x24), (0xfa, 0xfa, 0xfb));
        assert_eq!(t.answers(b"x\x1b[c\x1b[6n\x1b[?6n\x1b[?25l", fg, bg), b"\x1b[?1;2c\x1b[1;3R\x1b[?1;3R".to_vec());
        assert!(t.answers(b"plain \x1b[31m text", fg, bg).is_empty());
    }

    #[test]
    fn answers_a_status_report_after_the_ground_as_nvim_asks_them() {
        let t = super::Term::new(20, 5, 0);
        let (fg, bg) = ((0x1e, 0x20, 0x24), (0x13, 0x14, 0x17));
        assert_eq!(t.answers(b"\x1b]11;?\x07\x1b[5n", fg, bg), b"\x1b]11;rgb:1313/1414/1717\x07\x1b[0n".to_vec());
        assert!(t.answers(b"\x1b[?5n\x1b[15n", fg, bg).is_empty(), "only the plain status report");
    }

    #[test]
    fn a_program_that_asks_to_hear_of_theme_changes_is_remembered_and_answered() {
        let mut t = super::Term::new(20, 5, 0);
        let (fg, bg) = ((0x1e, 0x20, 0x24), (0xfa, 0xfa, 0xfb));
        assert_eq!(t.answers(b"\x1b[?2031$p", fg, bg), b"\x1b[?2031;2$y".to_vec(), "known, not set yet");
        t.feed(b"\x1b[?2004;2031h");
        assert!(t.theme_notify, "set among other modes");
        assert_eq!(t.answers(b"\x1b[?2031$p", fg, bg), b"\x1b[?2031;1$y".to_vec());
        assert_eq!(t.answers(b"\x1b[?996n", fg, bg), b"\x1b[?997;2n".to_vec(), "a light ground");
        assert_eq!(t.answers(b"\x1b[?996n", fg, (0x13, 0x14, 0x17)), b"\x1b[?997;1n".to_vec(), "a dark ground");
        t.feed(b"\x1b[?2031l");
        assert!(!t.theme_notify, "and reset");
        t.feed(b"\x1b[?20312h");
        assert!(!t.theme_notify, "another mode that starts with the same digits is not it");
    }

    #[test]
    fn answers_the_colour_questions_with_the_theme() {
        let t = super::Term::new(20, 5, 0);
        let (fg, bg) = ((0x1e, 0x20, 0x24), (0xfa, 0xfa, 0xfb));
        assert_eq!(t.answers(b"\x1b]11;?\x07", fg, bg), b"\x1b]11;rgb:fafa/fafa/fbfb\x07".to_vec(), "the ground, ended with BEL as asked");
        assert_eq!(t.answers(b"\x1b]10;?\x1b\\", fg, bg), b"\x1b]10;rgb:1e1e/2020/2424\x1b\\".to_vec(), "the text, ended with ST as asked");
        assert!(t.answers(b"\x1b]11;#000000\x07", fg, bg).is_empty(), "setting the colour is not a question");
    }

    use super::*;

    #[test]
    fn scroll_counter_never_overshoots_the_history() {
        let mut t = Term::new(10, 3, 100);
        t.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n");
        t.scroll_by(-50);
        let (offset, above, _) = t.history();
        assert_eq!(above, 0, "hit the top of history");
        assert_eq!(t.scroll, offset, "the counter must match the emulator");
        assert!(t.scroll_by(1), "a step down should work right away");
    }

    #[test]
    fn history_counts_lines_scrolled_off_and_restores_offset() {
        let mut t = Term::new(10, 3, 100);
        assert_eq!(t.history(), (0, 0, false));
        t.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n");
        let (offset, above, alt) = t.history();
        assert_eq!((offset, alt), (0, false));
        assert!(above >= 2, "there should be at least two lines above the screen, not {above}");
        t.scroll_by(-1);
        let (offset, _, _) = t.history();
        assert_eq!(offset, 1, "the probe shouldn't disturb the scroll position");
        assert_eq!(t.history().0, 1);
    }

    #[test]
    fn all_lines_gives_history_then_screen_and_restores_offset() {
        let mut t = Term::new(10, 3, 100);
        for i in 1..=8 {
            t.feed(format!("{i}\r\n").as_bytes());
        }
        t.scroll_by(-2);
        let lines = t.all_lines();
        assert_eq!(t.history().0, 2, "the probe doesn't disturb the scroll position");

        let text: Vec<&str> = lines.iter().map(|s| s.trim_end()).collect();
        assert_eq!(text, ["1", "2", "3", "4", "5", "6", "7", "8", ""]);
        assert_eq!(lines.len(), 6 + 3, "history plus screen height");
    }

    #[test]
    fn all_lines_handles_an_empty_history() {
        let mut t = Term::new(10, 3, 100);
        t.feed(b"hi");
        let lines = t.all_lines();
        assert_eq!(lines.len(), 3, "screen only");
        assert_eq!(lines[0].trim_end(), "hi");
    }

    #[test]
    fn title_from_osc_becomes_agent_name() {
        let mut t = Term::new(80, 24, 100);
        t.feed(b"\x1b]0;\xe2\x9c\xb3 [tmux] Sandbox AI\x07");
        assert_eq!(t.title(), Some("✳ [tmux] Sandbox AI"));
        assert_eq!(t.clean_title(), Some("[tmux] Sandbox AI"));
        t.feed(b"\x1b]0;(draft) ~/x\x07");
        assert_eq!(t.clean_title(), Some("(draft) ~/x"));
    }

    #[test]
    fn wheel_goes_to_child_only_when_it_asked() {
        let mut t = Term::new(80, 24, 100);
        assert_eq!(t.wheel_routing(), WheelRouting::Scrollback);

        t.feed(b"\x1b[?1049h");
        assert_eq!(t.wheel_routing(), WheelRouting::Arrows { app_cursor: false });
        t.feed(b"\x1b[?1h");
        assert_eq!(t.wheel_routing(), WheelRouting::Arrows { app_cursor: true });

        t.feed(b"\x1b[?1000h");
        assert!(t.wants_mouse());
        assert_eq!(t.wheel_routing(), WheelRouting::ToChild);
    }

    #[test]
    fn blocked_is_detected_from_permission_prompt() {
        let mut t = Term::new(80, 24, 100);
        t.feed("Do you want to proceed?".as_bytes());
        assert_ne!(t.state(), AgentState::Blocked, "a shell's text is not a question");
        t.set_blocked_text(crate::agents::get("claude").unwrap().agent.blocked_text);
        assert_eq!(t.state(), AgentState::Blocked);
    }

    /// Titles read from codex-cli 0.167.0; a newer Codex may word its questions differently.
    #[test]
    fn codexs_questions_on_the_live_screen_are_blocked_without_a_hook_and_its_prose_is_not() {
        let codex = crate::agents::blocked_text(Some("codex"));
        for title in &codex {
            for scrolled in [false, true] {
                let mut t = Term::new(80, 5, 100);
                t.set_blocked_text(codex.clone());
                for i in 0..20 {
                    t.feed(format!("line {i}\r\n").as_bytes());
                }
                t.feed(format!("{title} ls\r\n  2. No").as_bytes());
                if scrolled {
                    t.scroll_by(-10);
                    assert!(!t.screen().contents().contains(title.as_str()), "{title}: out of view");
                }
                assert_eq!(t.state(), AgentState::Blocked, "{title}, scrolled back: {scrolled}");
                assert_eq!(t.shows_question(), title.contains('1'), "{title}");
            }
        }
        let mut t = Term::new(80, 5, 100);
        t.set_blocked_text(codex.clone());
        t.feed("Do you want to proceed?\r\nWould you like to see the diff?\r\n\u{203a} ".as_bytes());
        assert_ne!(t.state(), AgentState::Blocked, "the model's prose is not a question");
        assert!(!t.shows_question());
        t.feed("\r\n  1. Yes, proceed (y)\r\n\u{203a} 2. No, and tell Codex what to do differently".as_bytes());
        assert!(t.shows_question(), "a numbered row whichever option the cursor is on");
        assert_eq!(t.state(), AgentState::Blocked);
    }

    /// Codex's approval as codex-cli 0.167.0 drew it live, and lines the person typed, which Codex also marks with "›".
    #[test]
    fn a_numbered_marker_is_a_question_only_inside_a_choice_list() {
        let screen = |text: &str| {
            let mut t = Term::new(80, 24, 100);
            t.set_blocked_text(crate::agents::blocked_text(Some("codex")));
            t.feed(text.as_bytes());
            t
        };
        let rows = ["Yes, proceed (y)", "Yes, and don't ask again for commands that start with `ls` (p)", "No, and tell Codex what to do differently (esc)"];
        for on in 0..2 {
            let list: Vec<String> = rows.iter().enumerate().map(|(i, r)| format!("{} {}. {r}", if i == on { "\u{203a}" } else { " " }, i + 1)).collect();
            let t = screen(&format!("Would you like to run the following command?\r\n\r\n  $ ls\r\n\r\n{}\r\n\r\n  Press enter to confirm or esc to cancel", list.join("\r\n")));
            assert_eq!(t.state(), AgentState::Blocked, "the selection on row {}", on + 1);
            assert!(t.shows_question(), "the selection on row {}", on + 1);
        }
        for (case, text) in [
            ("typed in the composer", "\u{203a} 1. Reply with just the word ok"),
            ("typed in the composer above its footer", "\u{2022} ok\r\n\r\n\u{203a} 1. Reply with just the word ok\r\n  ? for shortcuts"),
            ("typed above a number that is no option", "\u{203a} 1. x\r\n  2.5 is fine"),
            ("in history above an idle composer", "\u{203a} 1. Reply with just the word ok\r\n\r\n\u{2022} ok\r\n\r\n\u{203a} Ask Codex to do anything"),
        ] {
            let t = screen(text);
            assert_ne!(t.state(), AgentState::Blocked, "{case}");
            assert!(!t.shows_question(), "{case}");
        }
        let t = screen("\u{203a} 1. a\r\n  2. b");
        assert_eq!(t.state(), AgentState::Blocked, "the known false question: two numbered lines typed have a list's shape");
    }

    /// A list whose rows are `options`, the one at `on` marked, read with `agent`'s blocked text.
    fn choice_list(agent: &str, marker: &str, title: &str, options: &[&str], on: usize) -> Term {
        let list: Vec<String> = options.iter().enumerate().map(|(i, o)| format!("{} {}. {o}", if i == on { marker } else { " " }, i + 1)).collect();
        let mut t = Term::new(80, 24, 100);
        t.set_blocked_text(crate::agents::blocked_text(Some(agent)));
        t.feed(format!("{title}{}", list.join("\r\n")).as_bytes());
        t
    }

    /// Claude Code's question view as 2.1.325 draws it: a description row under each option.
    #[test]
    fn a_choice_list_is_found_past_description_rows() {
        let options = ["A\r\n     description of A", "B\r\n     description of B", "C\r\n     description of C"];
        for on in 0..3 {
            let t = choice_list("claude", "\u{276f}", "Which approach should I take?\r\n\r\n", &options, on);
            assert_eq!(t.state(), AgentState::Blocked, "the selection on {}", on + 1);
            assert!(t.shows_question(), "the selection on {}", on + 1);
        }
        let options = ["A\r\n     3.0 is faster", "B\r\n     description of B"];
        let t = choice_list("claude", "\u{276f}", "Which approach should I take?\r\n\r\n", &options, 0);
        assert!(t.shows_question(), "a description that starts with a number is no option");
    }

    #[test]
    fn a_choice_list_is_found_past_a_wrapped_label() {
        let options = ["Yes, proceed (y)", "Yes, and don't ask again for commands that\r\n     start with `ls` (p)", "No, and tell Codex what to do differently (esc)"];
        for on in [0, 2] {
            let t = choice_list("codex", "\u{203a}", "", &options, on);
            assert_eq!(t.state(), AgentState::Blocked, "the selection on {}", on + 1);
            assert!(t.shows_question(), "the selection on {}", on + 1);
        }
    }

    #[test]
    fn an_answered_question_is_work_once_it_leaves_the_live_screen() {
        let mut t = Term::new(40, 5, 100);
        t.set_blocked_text(crate::agents::get("claude").unwrap().agent.blocked_text);
        t.set_hook_state(Some(AgentState::Blocked));
        t.tick_state();
        assert_eq!(t.state(), AgentState::Blocked, "asked, the question not drawn yet: still asks");
        for i in 0..20 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        t.feed("Do you want to proceed?\r\n❯ 1. Yes".as_bytes());
        t.tick_state();
        assert_eq!(t.state(), AgentState::Blocked);
        t.scroll_by(-10);
        t.tick_state();
        assert_eq!(t.state(), AgentState::Blocked, "scrolling the question out of view is no answer");
        t.scroll_by(10);
        t.feed("\x1b[2J\x1b[HWhich one?\r\n  1. Red\r\n❯ 2. Blue".as_bytes());
        t.gone_since = Some(std::time::Instant::now() - ANSWER_AFTER * 2);
        t.tick_state();
        assert_eq!(t.state(), AgentState::Blocked, "the cursor on another option is no answer");
        t.feed(b"\x1b[2J\x1b[HRunning cargo test");
        t.tick_state();
        assert_eq!(t.state(), AgentState::Blocked, "gone for a moment may be a redraw");
        t.gone_since = Some(std::time::Instant::now() - ANSWER_AFTER * 2);
        t.tick_state();
        assert_eq!(t.state(), AgentState::Working, "the question left the screen: answered");
        t.feed("\x1b[2J\x1b[HDo you want to edit?\r\n❯ 1. Yes".as_bytes());
        t.tick_state();
        assert_eq!(t.state(), AgentState::Blocked, "a second question asks again");
        t.set_hook_state(Some(AgentState::Working));
        t.set_hook_state(Some(AgentState::Blocked));
        assert_eq!(t.state(), AgentState::Blocked, "a new ask from the hook forgets the last answer at once");
        t.feed(b"\x1b[2J\x1b[Hsomething else");
        t.tick_state();
        assert_eq!(t.state(), AgentState::Blocked, "a question never seen on screen keeps the hook's word");
    }

    #[test]
    fn finished_work_shows_done_until_seen() {
        let mut t = Term::new(80, 24, 100);
        t.feed(b"hello");
        t.tick_state(); // working
        t.last_output = std::time::Instant::now() - IDLE_AFTER * 2;
        t.started = std::time::Instant::now() - STARTUP_GRACE * 2;
        assert!(t.tick_state(), "finished, and nobody's looked yet: the caller must redraw");
        assert_eq!(t.state(), AgentState::Done);
        t.mark_seen();
        assert!(!t.tick_state(), "nothing new");
        assert_eq!(t.state(), AgentState::Idle);
    }

    #[test]
    fn an_agent_without_a_hook_works_only_on_sustained_output_and_is_done_after_a_longer_quiet() {
        let now = std::time::Instant::now;
        let mut t = Term::new(80, 24, 100);
        t.set_blocked_text(crate::agents::get("claude").unwrap().agent.blocked_text);
        t.started = now() - STARTUP_GRACE * 2;
        t.tick_state();
        // a redraw after a resize, or a clock ticking once a second: short runs, never work, never done
        for _ in 0..3 {
            t.last_output = now() - IDLE_AFTER * 2;
            t.feed(b"redraw");
            t.tick_state();
            assert_eq!(t.state(), AgentState::Idle, "a short run is not work");
        }
        // a run that goes on: work, which a pause shorter than AGENT_QUIET does not end
        t.burst_from = now() - SUSTAINED * 2;
        t.feed(b"thinking");
        t.tick_state();
        assert_eq!(t.state(), AgentState::Working);
        t.last_output = now() - IDLE_AFTER * 2;
        t.sustained_at = Some(now() - IDLE_AFTER * 2);
        t.tick_state();
        assert_eq!(t.state(), AgentState::Working, "a subagent's pause is not done");
        t.sustained_at = Some(now() - AGENT_QUIET * 2);
        assert!(t.tick_state());
        assert_eq!(t.state(), AgentState::Done, "after the quiet, done until seen");
        // its hook decides once it writes
        t.set_hook_state(Some(AgentState::Working));
        assert_eq!(t.state(), AgentState::Working);
    }

    #[test]
    fn activity_is_a_change_of_state_not_every_byte() {
        let mut t = Term::new(80, 24, 100);
        t.started = std::time::Instant::now() - STARTUP_GRACE * 2;
        t.feed(b"prompt");
        t.tick_state();
        assert_eq!(t.changed_at(), None, "launch is not activity");
        t.last_output = std::time::Instant::now() - IDLE_AFTER * 2;
        t.tick_state();
        let finished = t.changed_at().expect("working -> idle is activity");
        t.feed(b"more");
        t.tick_state();
        let started = t.changed_at().unwrap();
        assert!(started > finished, "starting again is newer");
        t.feed(b"still going");
        t.tick_state();
        assert_eq!(t.changed_at(), Some(started), "output while working moves nothing");
    }

    #[test]
    fn a_replayed_screen_is_neither_activity_nor_done() {
        let mut t = Term::new(80, 24, 100);
        t.replay(b"old text from before the restart");
        t.tick_state();
        t.started = std::time::Instant::now() - STARTUP_GRACE * 2;
        t.last_output = std::time::Instant::now() - IDLE_AFTER * 2;
        t.tick_state();
        assert_eq!(t.state(), AgentState::Idle);
        assert_eq!(t.changed_at(), None);
    }

    #[test]
    fn an_update_keeps_recent_activity_and_unseen_done() {
        let mut t = Term::new(80, 24, 100);
        t.started = std::time::Instant::now() - STARTUP_GRACE * 2;
        t.feed(b"work");
        t.tick_state();
        t.last_output = std::time::Instant::now() - IDLE_AFTER * 2;
        t.tick_state();
        assert_eq!(t.state(), AgentState::Done);

        let (since, unseen) = t.activity();
        let mut u = Term::new(80, 24, 100);
        u.restore(&t.dump(), 0);
        u.carry(since, unseen);
        u.started = std::time::Instant::now() - STARTUP_GRACE * 2;
        u.tick_state();
        assert_eq!(u.state(), AgentState::Done, "the ✓ survives");
        let (was, now) = (t.changed_at().unwrap(), u.changed_at().unwrap());
        assert!(now.max(was) - now.min(was) < std::time::Duration::from_millis(100), "so does the moment");
    }

    #[test]
    fn fresh_empty_pane_is_unknown_not_idle() {
        let t = Term::new(80, 24, 100);
        let mut t2 = t;
        t2.last_output = std::time::Instant::now() - IDLE_AFTER * 2;
        assert_eq!(t2.state(), AgentState::Unknown);
    }

    #[test]
    fn a_quiet_shell_builds_no_screen_text_per_tick() {
        let mut t = Term::new(200, 50, 100);
        t.feed(b"$ ls");
        t.started = std::time::Instant::now() - STARTUP_GRACE * 2;
        t.last_output = std::time::Instant::now() - IDLE_AFTER * 2;
        CONTENTS.with(|c| c.set(0));
        for _ in 0..10 {
            t.tick_state();
        }
        assert_eq!(t.state(), AgentState::Idle);
        assert_eq!(CONTENTS.with(|c| c.get()), 0);
        t.set_blocked_text(vec!["Do you want".into()]);
        t.tick_state();
        assert_eq!(CONTENTS.with(|c| c.get()), 1, "an agent's prompt is still read");
    }

    #[test]
    fn the_idle_prompt_is_an_empty_input_where_the_cursor_is() {
        let (idle, busy, placeholder) = (["\u{203a}".to_string()], ["esc to interrupt".to_string()], ["Ask anything".to_string()]);
        let p = Prompt { idle: &idle, busy: &busy, placeholder: &placeholder, hides_cursor: false, busy_at: BusyAt::Anywhere };
        let term = |bytes: &str| {
            let mut t = Term::new(40, 20, 0);
            t.feed(bytes.as_bytes());
            t
        };
        assert_eq!(term("\n\u{203a} ").idle_prompt(&p), Some(1), "the cursor in the empty prompt");
        assert_eq!(term("\u{203a} \x1b[2mrun the tests\x1b[0m\x1b[1;3H").idle_prompt(&p), Some(0), "a dim suggestion is not typed text");
        assert_eq!(term("\u{203a} Ask anything\x1b[1;3H").idle_prompt(&p), Some(0), "the placeholder");
        assert_eq!(term("\u{203a} half typed").idle_prompt(&p), None, "a draft of the person's");
        assert_eq!(term("\u{203a} a draft long enough to wrap over the edge of the row").idle_prompt(&p), None, "a wrapped draft");
        assert_eq!(term("\u{203a} earlier\r\n\r\nWhich colour?\r\n> ").idle_prompt(&p), None, "a form below a blank row");
        assert_eq!(term(" \u{203a} 1. Yes").idle_prompt(&p), None, "a row that starts elsewhere");
        assert_eq!(term("\u{203a} \x1b[5;1H").idle_prompt(&p), None, "the cursor on a blank row");
        assert_eq!(term("\u{203a} \x1b[?25l").idle_prompt(&p), None, "a hidden cursor");
        assert_eq!(term("\u{203a} \x1b[?25l").idle_prompt(&Prompt { hides_cursor: true, ..p }), Some(0), "unless the agent always hides it");
        assert_eq!(term("Working (esc to interrupt)\r\n\r\n\u{203a} ").idle_prompt(&p), None, "busy above the prompt");
        assert_eq!(term("said: esc to interrupt\r\n\n\n\n\n\n\n\n\n\n\u{203a} ").idle_prompt(&p), Some(10), "words far above are not the agent's status");
        assert_eq!(term("said: esc to interrupt\r\n\n\n\n\n\n\n\n\u{203a} ").idle_prompt(&p), None, "words 8 rows above may be");
        assert_eq!(term("\u{203a} ").idle_prompt(&Prompt::default()), None, "no idle text: never");
        // after a paste of two paragraphs that names the busy text, the prompt stays where it was
        let pasted = term("\n\n\u{203a} [message] esc to interrupt\r\n\r\n  second paragraph");
        assert!(pasted.kept_prompt(&p, 2, 4));
        assert!(!pasted.kept_prompt(&p, 2, 1), "not past the rows the paste can take");
        assert!(!term("\n\n\u{203a} [message]\r\nWorking (esc to interrupt)\r\n\r\nWhich colour?\r\n> ").kept_prompt(&p, 2, 2), "a form below the input");
        let boxed = "\n\n\u{203a} an older prompt\r\n\u{256d}\u{2500}\u{2500}\u{256e}\r\n\u{2502} Which colour?\r\n\u{2502} > ";
        assert!(!term(boxed).kept_prompt(&p, 6, 10), "a box ends the walk: the prompt above it is history");
        // busy words in the conversation are not the agent's status line, wherever the agent draws that
        let at = |busy_at| Prompt { busy_at, ..p };
        let draft = "Working (esc to interrupt)\r\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\r\n\u{203a} one\r\n\r\n  two";
        assert_eq!(term(draft).prompt_busy(&at(BusyAt::AboveRule)), Some(true), "a draft of two paragraphs under a rule");
        assert_eq!(term(draft).prompt_busy(&at(BusyAt::Above)), None, "with no rule of its own the walk stops at a blank row");
        let said = "\u{203a} you said esc to interrupt\r\n\u{2022} done\r\n\r\n";
        assert_eq!(term(&format!("{said}\u{2500}\u{2500}\r\n\u{203a} \r\n\u{2500}\u{2500}\r\n  footer\x1b[5;3H")).idle_prompt(&at(BusyAt::Below)), Some(4), "below: the conversation above");
        assert_eq!(term(&format!("{said}\u{2500}\u{2500}\r\n\u{203a} \r\n\u{2500}\u{2500}\r\n  mode \u{b7} esc to interrupt\x1b[5;3H")).idle_prompt(&at(BusyAt::Below)), None, "below: the footer");
        assert_eq!(term(&format!("{said}\u{203a} ")).idle_prompt(&at(BusyAt::Above)), Some(3), "above: the last line is not busy");
        assert_eq!(term(&format!("{said}\u{2022} Working (1s \u{2022} esc to interrupt)\r\n\r\n\u{203a} ")).idle_prompt(&at(BusyAt::Above)), None, "above: the working line");
        let rule = "\u{2500}".repeat(40);
        assert_eq!(term(&format!("{said}{rule}\r\n\u{203a} ")).idle_prompt(&at(BusyAt::AboveRule)), Some(4), "above the rule: a blank row");
        assert_eq!(term(&format!("{said}  .. thinking (1s \u{b7} esc to interrupt)\r\n{rule}\r\n\u{203a} ")).idle_prompt(&at(BusyAt::AboveRule)), None, "above the rule: the spinner");
        assert_eq!(term(&format!("\r\n  .. thinking (1s \u{b7} esc to\r\n  interrupt)\r\n{rule}\r\n\u{203a} ")).idle_prompt(&at(BusyAt::AboveRule)), None, "above the rule: wrapped over two rows");
        // a status line cut at a narrow pane's edge still says busy; a narrower pane is never typed into
        assert_eq!(term("\u{203a} \r\n\r\n  mode \u{b7} esc t\u{2026}\x1b[1;3H").idle_prompt(&at(BusyAt::Below)), None, "cut");
        assert_eq!(term("\u{203a} \r\n\r\n  mode \u{b7} esc to i\u{2026}\x1b[1;3H").idle_prompt(&at(BusyAt::Below)), None, "cut later");
        assert_eq!(term("\u{203a} \r\n\r\n  a long desc\u{2026}\x1b[1;3H").idle_prompt(&at(BusyAt::Below)), Some(0), "a cut word that only ends like it");
        assert!(shows_busy("(esc\u{2026}", "(esc to cancel") && !shows_busy("  electr\u{2026}", "esc to cancel"));
        assert_eq!(term("\u{2022} Working (1s \u{2022} esc\u{2026}\r\n\r\n\u{203a} ").idle_prompt(&at(BusyAt::Above)), None, "cut after 3 letters");
        let mut narrow_pane = Term::new(29, 10, 0);
        narrow_pane.feed("\u{203a} ".as_bytes());
        assert_eq!(narrow_pane.idle_prompt(&p), None, "29 columns");
        // a pasted file tree or separator, drawn indented in the input, is not a box or a rule
        let tree = format!("\n\n\u{203a} [message]\r\n  \u{2514}\u{2500}\u{2500} a.rs\r\n  {}\r\n  end", "\u{2500}".repeat(30));
        assert!(term(&tree).kept_prompt(&p, 2, 5), "the walk goes past the message's own lines");
        assert!(!term(&format!("\n\n\u{203a} [message]\r\n{rule}\r\n  end")).kept_prompt(&p, 2, 5), "a rule from the left edge across ends it");
        assert!(!term("\n\n\u{203a} [message]\r\n \u{2570}\u{2500}\u{2500}\u{256f}\r\n  end").kept_prompt(&p, 2, 5), "a corner in column 1 ends it");
        // a placeholder wrapped or cut by a narrow pane is still the empty input
        let wide = ["Type your message or @path/to/file".to_string()];
        let narrow = Prompt { placeholder: &wide, ..p };
        assert_eq!(term("\u{203a}  Type your message or\r\n   @path/to/file\x1b[1;3H").idle_prompt(&narrow), Some(0), "wrapped");
        assert_eq!(term("\u{203a}  Type your message or @pa\u{2026}\x1b[1;3H").idle_prompt(&narrow), Some(0), "cut");
        assert_eq!(term("\u{203a} Type").idle_prompt(&narrow), None, "a short draft that starts like it is a draft");
    }

    #[test]
    fn priority_orders_loud_before_quiet() {
        assert!(AgentState::Failed.priority() > AgentState::Blocked.priority());
        assert!(AgentState::Blocked.priority() > AgentState::Done.priority());
        assert!(AgentState::Done.priority() > AgentState::Working.priority());
        assert!(AgentState::Working.priority() > AgentState::Idle.priority());
        assert!(AgentState::Idle.priority() > AgentState::Unknown.priority());
    }
}
