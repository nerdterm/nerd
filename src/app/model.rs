use super::*;

/// One pane: a process, its pseudoterminal, and the parsed screen state.
pub struct Pane {
    pub id: PaneId,
    pub term: Term,
    pub pty: Pty,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    /// Name given by the human. Empty means the border shows the command instead.
    pub label: Option<String>,
    /// The agent that holds a session, and its id.
    pub agent_session: Option<(String, String)>,
    /// Foreground command and agent name, read from the process table — not
    /// argv, since a human might type `claude` inside a plain shell.
    pub agent: Option<String>,
    /// The session a restore brings back, until its agent is `UP` with its session known: a restart before that must not lose it.
    // ceiling: one whose agent never came up here and was opened in another pane is resumed in both; comparing the panes at the save would tell. One the person closes before `UP` comes back once more.
    pub(super) awaited: Option<(String, String)>,
    /// When the agent here now was first seen.
    pub(super) came: Instant,
    /// The session of the agent that left last, and when.
    pub(super) left: Option<((String, String), Instant)>,
    /// When a process table last showed an agent here.
    pub(super) seen: Option<Instant>,
    /// Its agent ends of a forced quit's signal, and is to be resumed.
    pub(super) cut: Option<super::cut::Cut>,
    pub command: String,
    /// What the agent and its subagents are doing, from the hook's files.
    pub activity: crate::hook::Activity,
    /// Those files as last parsed: unchanged ones are not read again.
    pub(super) activity_key: [Option<(std::time::SystemTime, u64)>; 2],
    /// A key that stops a turn went to its agent at work: when, and whether the agent was back at its prompt at the last look.
    pub(super) stopping: Option<(Instant, bool)>,
    /// A program in front of the shell left mouse reporting on.
    pub(super) mouse_left_on: bool,
    /// What the pane's programs may reach: files and network.
    pub isolation: crate::policy::Isolation,
    /// The chunk being parsed, answered once its last slice is.
    pub(super) unanswered: Option<Vec<u8>>,
    /// The last turn left output waiting: in the pty, or queued in the term.
    pub(super) behind: bool,
}

/// A restored agent that ran this long came up; one that ends sooner failed, and its session is kept.
const UP: Duration = Duration::from_secs(10);

/// An agent not back at its prompt this long after the key that stops a turn went on working.
const STOPPING: Duration = Duration::from_secs(10);

impl Pane {
    pub(crate) fn new(id: PaneId, term: Term, pty: Pty, cwd: PathBuf, argv: Vec<String>) -> Self {
        Pane {
            id,
            term,
            pty,
            cwd,
            command: argv_name(&argv),
            argv,
            label: None,
            agent_session: None,
            agent: None,
            awaited: None,
            came: Instant::now(),
            left: None,
            seen: None,
            cut: None,
            activity: Default::default(),
            activity_key: [None, None],
            stopping: None,
            mouse_left_on: false,
            isolation: Default::default(),
            unanswered: None,
            behind: false,
        }
    }

    /// Parses what is queued, then takes up to `n` chunks one at a time, since `answers` reads the cursor after each;
    /// stops between slices once `deadline` passed. Returns (anything taken or parsed, output still waiting).
    pub(super) fn pump(&mut self, n: usize, deadline: Option<Instant>, trace: bool, theme: &crate::render::Theme) -> (bool, bool) {
        let rgb = |c: ratatui::style::Color| match c {
            ratatui::style::Color::Rgb(r, g, b) => (r, g, b),
            _ => (0, 0, 0),
        };
        let (fg, bg) = (rgb(theme.text), rgb(theme.ground));
        let mut took = 0;
        let mut parsed = false;
        let left = loop {
            if self.term.queued() {
                parsed = true;
                if !self.term.parse(deadline) {
                    break true;
                }
            }
            if let Some(bytes) = self.unanswered.take() {
                self.watch_mouse();
                let ans = self.term.answers(&bytes, fg, bg);
                if !ans.is_empty() {
                    self.pty.reply(&ans);
                }
            }
            // Past the deadline a turn that has parsed takes no next chunk: one slice per pane per round.
            if took == n || (parsed && deadline.is_some_and(|d| Instant::now() >= d)) {
                break true;
            }
            let Some(bytes) = self.pty.next() else { break false };
            if trace && bytes.windows(3).any(|w| w == b"\x1b]4" || w == b"\x1b]1") {
                crate::log::debug(&format!("trace pane {} OSC: {} bytes", self.id, bytes.len()));
            }
            self.term.take(&bytes);
            self.unanswered = Some(bytes);
            took += 1;
        };
        let hits = self.term.take_hits();
        if hits != 0 {
            let line = format!("pane {}: output over nerd's limits was cut ({})", self.id, crate::term::describe_hits(hits));
            crate::log::warn_every("pane output cut", Duration::from_secs(10), &line);
        }
        self.behind = left;
        (parsed || took > 0, left)
    }

    /// What is queued now, an open update included, parsed before nerd reads the screen at an Update or exit.
    pub(super) fn drain(&mut self, deadline: Option<Instant>, trace: bool, theme: &crate::render::Theme) {
        self.term.release_hold();
        self.pump(crate::pty::QUEUE, deadline, trace, theme);
        self.term.release_hold();
        self.term.parse(deadline);
    }

    /// A program killed with the mouse on never turns it off, and the shell after it would get every move as typed text.
    fn watch_mouse(&mut self) {
        let Some(shell) = self.pty.shell_pid().filter(|_| self.argv == super::lifecycle::shell_argv()) else { return };
        let Some(front) = self.pty.foreground() else { return };
        let (left_on, off) = mouse_step(self.mouse_left_on, front == shell as i32, self.term.wants_mouse());
        self.mouse_left_on = left_on;
        if off {
            self.term.mouse_off();
        }
    }

    /// What the pane is called: the human's name, the agent in it, or the command it runs.
    pub fn label(&self) -> String {
        self.label.clone().or_else(|| self.agent.clone()).unwrap_or_else(|| self.command.clone())
    }

    /// What the probe worker found: the foreground from the process table, and the hook's files.
    pub(super) fn apply_probe(&mut self, found: Probed) {
        // Where the shell is now: a pane beside it, a restore and plugins follow its `cd`.
        if let Some(cwd) = found.cwd {
            self.cwd = cwd;
        }
        let held = self.agent_session.clone();
        // With no process table, as once the broker is gone, nothing says the agent left: its session stays for a restart.
        // ceiling: one the person closed meanwhile is resumed once more; only the table tells.
        if found.fg.is_some() || found.session.is_some() {
            self.agent_session = found.session;
        }
        if let Some(fg) = found.fg {
            // Another agent in its place, or closed after it was up: the person has decided. One that ends sooner failed to start.
            let closed = self.agent.is_some() && fg.agent.is_none() && self.came.elapsed() >= UP;
            if closed || fg.agent.is_some() && fg.agent.as_ref() != self.awaited.as_ref().map(|a| &a.0) {
                self.awaited = None;
            }
            if fg.agent != self.agent {
                self.came = Instant::now();
            }
            if fg.agent != self.agent {
                self.term.set_blocked_text(crate::agents::blocked_text(fg.agent.as_deref()));
            }
            if self.agent.is_some() && fg.agent.is_none() {
                self.left = held.map(|s| (s, Instant::now()));
            }
            if fg.agent.is_some() {
                self.seen = Some(Instant::now());
            }
            self.agent = fg.agent;
            if self.agent.is_some() && self.agent_session.is_some() && self.came.elapsed() >= UP {
                self.awaited = None;
            }
            self.command = fg.command;
        }
        if let Some(cut) = &mut self.cut {
            cut.free = found.free;
        }
        if found.key != self.activity_key {
            self.activity_key = found.key;
            let before = std::mem::take(&mut self.activity);
            if let Some(a) = found.activity {
                self.activity = a;
                self.activity.carry_starts(&before, crate::hook::now());
            }
        }
        let word = self.stopped(found.hook);
        self.term.set_hook_state(with_subagents(word, self.activity.live(crate::hook::now())));
    }

    /// Before what the person typed goes to the pane: Escape and Control + C, as any layout sends them, stop an agent's
    /// turn, and no hook nerd installs is told of it.
    pub(super) fn typed(&mut self, bytes: &[u8]) {
        let stops = matches!(bytes, b"\x1b" | b"\x03");
        if !stops && self.stopping.is_none() {
            return;
        }
        let Some(agent) = self.agent.as_deref().and_then(crate::agents::get) else { return };
        let looks = super::deliver::looks(&agent.agent);
        if stops {
            if self.term.stoppable(&looks) {
                self.stopping = Some((Instant::now(), false));
            }
            return;
        }
        match self.term.prompt_busy(&looks) {
            // it works on: a menu this key opens may hide the status line
            Some(true) => self.stopping = None,
            // the next prompt: its own hook speaks from here
            Some(false) if bytes == b"\r" => self.stopping = None,
            _ => {}
        }
    }

    /// The hook's word; `idle`, written where the hook writes, once a stopped agent was at its prompt at two looks in a row.
    // ceiling: read off the screen, so an agent that hides its status line by itself within `STOPPING` of the key reads as stopped until its next tool call; Claude Code's Interrupt hook (2.1.335 on), a new entry in the person's settings, is the way past.
    fn stopped(&mut self, word: Option<AgentState>) -> Option<AgentState> {
        let Some((at, rested)) = self.stopping else { return word };
        let Some(agent) = self.agent.as_deref().and_then(crate::agents::get).filter(|_| at.elapsed() < STOPPING) else {
            self.stopping = None;
            return word;
        };
        // this look may have read the file before the hook wrote the turn's start
        let rests = matches!(word, Some(AgentState::Working | AgentState::Blocked)) && self.term.at_rest(&super::deliver::looks(&agent.agent));
        if !(rests && rested) {
            self.stopping = Some((at, rests));
            return word;
        }
        self.stopping = None;
        match crate::hook::write_state(self.id, "idle") {
            Ok(()) => Some(AgentState::Idle),
            Err(e) => {
                crate::log::warn_limited("stopped agent not written", &format!("pane {}: its agent was stopped, and the state was not written: {e}", self.id));
                word
            }
        }
    }
}

/// While a program is in front: whether it has the mouse on. Back at the shell: turn it off if the program left it on.
pub(super) fn mouse_step(left_on: bool, shell_in_front: bool, wants: bool) -> (bool, bool) {
    if shell_in_front { (false, left_on && wants) } else { (wants, false) }
}

/// The agent ends its own turn while a background subagent works, so the hook writes `idle`
/// with work still running underneath. `blocked` stays untouched: that one is about the human.
pub(super) fn with_subagents(state: Option<AgentState>, running: bool) -> Option<AgentState> {
    match state {
        Some(AgentState::Idle) if running => Some(AgentState::Working),
        other => other,
    }
}

pub struct Tab {
    pub name: Option<String>,
    pub layout: Layout,
    pub panes: HashMap<PaneId, Pane>,
    /// The isolation a new pane here starts with; None: the space's.
    pub isolation_new: Option<crate::policy::Isolation>,
}

/// An agent's terminal title, its mark already off, as a topic: not the agent's own name, which it shows when idle.
/// ceiling: an agent whose idle title is a product name other than "<agent>" or "<agent> code" shows it as a topic.
/// Its controls and direction marks go (a title is any program's text), and a trailing counter such as "(12s)",
/// which would move every tab after it each second.
fn topic(title: &str, agent: &str) -> Option<String> {
    let mut t = crate::mail::clean(title).replace(['\n', '\t'], " ");
    if t.ends_with(')')
        && let Some(open) = t.rfind('(')
        && t[open..].chars().any(|c| c.is_ascii_digit())
    {
        t.truncate(open);
    }
    let t = t.trim().to_string();
    let low = t.to_lowercase();
    (!t.is_empty() && low != agent && low != format!("{agent} code")).then_some(t)
}

impl Tab {
    /// Its name for routes, menus and search: the human's name, or its number. The tab bar adds `work`.
    pub fn label(&self, index: usize) -> String {
        self.name.clone().unwrap_or_else(|| (index + 1).to_string())
    }

    /// What runs in a tab the human has not named, after its number in the tab bar: the focused pane's agent's
    /// topic from its terminal title, else its program and git branch. Shown only: a route never names it.
    pub fn work(&self) -> Option<String> {
        if self.name.is_some() {
            return None;
        }
        let p = self.panes.get(&self.layout.focused())?;
        let program = p.agent.clone().unwrap_or_else(|| p.command.clone());
        if let Some(topic) = p.agent.as_deref().and_then(|a| topic(p.term.clean_title()?, a)) {
            return Some(topic);
        }
        // A remote shell's folder is not this Mac's: no branch for it.
        let remote = matches!(p.command.as_str(), "ssh" | "mosh" | "et");
        Some(match crate::chrome::git_branch(&p.cwd).filter(|_| !remote) {
            Some(b) => format!("{program} · {b}"),
            None => program,
        })
    }

    pub(super) fn focused_mut(&mut self) -> Option<&mut Pane> {
        let id = self.layout.focused();
        self.panes.get_mut(&id)
    }
}

/// A workspace: one project with its own set of tabs.
pub struct Space {
    /// Name given by the human. Empty means we use the folder name.
    pub name: Option<String>,
    pub cwd: PathBuf,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    /// The isolation a new pane here starts with; None: everything open.
    pub isolation_new: Option<crate::policy::Isolation>,
    /// The file tree and the editors beside it: this space's own, shown only while it is the active one.
    pub files: Files,
}

/// A space's file block: its tree, and the editor panes nerd opened beside it. Other spaces do not show them.
#[derive(Default)]
pub struct Files {
    /// None: the tree is closed in this space.
    pub tree: Option<crate::tree::Tree>,
    /// The tree is folded to its strip and the content takes the block.
    pub folded: bool,
    /// The tree and its preview take the whole screen; panes are not drawn.
    pub zoom: bool,
    /// The preview last asked of a plugin or a public built-in for this tree.
    pub(super) asked: Option<Asked>,
    pub editors: BlockEditors,
    /// The preview has the content part though the block holds editors (they keep running and their size, unseen),
    /// or though File preview is off (a picture opened with Enter).
    pub(super) over: bool,
    /// On top of the preview while it shows a text file because the block's editor cannot take it: why, and the fix.
    pub(super) unreachable: Option<String>,
    /// An explicit open waiting for the preview worker to say whether its file is text, with its line.
    pub(super) opening: Option<(PathBuf, Option<u32>)>,
    /// The file the preview shows, as nerd's editor took it: its buffer, or why it cannot be edited.
    pub(super) edit: Option<EditShown>,
    /// Where this block's caret is in each buffer it showed.
    pub(crate) carets: HashMap<PathBuf, crate::edit::Caret>,
    /// An explicit open into nerd's editor waiting for its file to load: the file, resolved, and its line.
    pub(super) goto: Option<(PathBuf, Option<u32>)>,
    /// A file a plugin or a built-in shows in a view of its own, opened in nerd's editor on purpose, by its shown path.
    pub(super) opened: Option<PathBuf>,
}

/// What nerd's editor made of the file the preview shows, by the path the tree shows it under.
#[derive(Clone, Debug, PartialEq)]
pub struct EditShown {
    pub(super) shown: PathBuf,
    /// The buffer's key in `App::edits`, or why the file is not edited here.
    pub(super) file: Result<PathBuf, String>,
}

/// The block's editor panes: never a shell, never a message recipient, never in the sidebar or Search.
#[derive(Default)]
pub struct BlockEditors {
    /// None while the block holds no editor: a layout cannot be empty.
    pub layout: Option<Layout>,
    pub panes: HashMap<PaneId, Pane>,
    /// The files each editor opened at nerd's request, as its answers tell.
    // ceiling: a file closed inside the editor by its own command stays here; the way past is the editor telling nerd.
    pub opened: HashMap<PaneId, std::collections::BTreeSet<PathBuf>>,
    /// The file nerd last sent each editor: Split opens it in a new editor.
    pub shown: HashMap<PaneId, PathBuf>,
    /// The files each editor last said it has unsaved changes in: `✎` in the tree.
    pub modified: HashMap<PaneId, std::collections::BTreeSet<PathBuf>>,
}

impl BlockEditors {
    /// The file editor `id` was last sent, then the others it holds by path; none for a pane not in the block.
    pub(super) fn files_of(&self, id: PaneId) -> Vec<PathBuf> {
        let shown = self.shown.get(&id);
        shown.into_iter().chain(self.opened.get(&id).into_iter().flatten().filter(|p| Some(*p) != shown)).cloned().collect()
    }

    /// A pane under the block's focused one, taking the focus.
    pub(super) fn add(&mut self, pane: Pane) {
        match self.layout.as_mut() {
            Some(l) => l.split(Dir::Vertical, pane.id),
            None => self.layout = Some(Layout::new(pane.id)),
        }
        self.panes.insert(pane.id, pane);
    }

    /// Takes a pane out of the block; the last one leaves no layout.
    pub(super) fn remove(&mut self, id: PaneId) -> Option<Pane> {
        let pane = self.panes.remove(&id)?;
        self.opened.remove(&id);
        self.shown.remove(&id);
        self.modified.remove(&id);
        if let Some(l) = self.layout.as_mut().filter(|l| l.pane_count() > 1) {
            l.close(id);
        } else {
            self.layout = None;
        }
        Some(pane)
    }
}

/// Where a pane lives: a tab of a space, or that space's file block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Tab(usize, usize),
    Files(usize),
}

impl Place {
    /// The space and tab of a pane in a tab; None for a block editor.
    pub fn tab(self) -> Option<(usize, usize)> {
        match self {
            Place::Tab(si, ti) => Some((si, ti)),
            Place::Files(_) => None,
        }
    }

    pub fn space(self) -> usize {
        match self {
            Place::Tab(si, _) | Place::Files(si) => si,
        }
    }
}

impl Space {
    /// The panes in this space's tabs: the ones mail, `nerd agents`, the sidebar and Search may reach.
    pub fn tab_panes(&self) -> impl Iterator<Item = &Pane> {
        self.tabs.iter().flat_map(|t| t.panes.values())
    }

    /// Every pane of the space, the block's editors included: for nerd's own lifecycle, never for who may reach a pane.
    pub fn all_panes(&self) -> impl Iterator<Item = &Pane> {
        self.tab_panes().chain(self.files.editors.panes.values())
    }

    pub fn all_panes_mut(&mut self) -> impl Iterator<Item = &mut Pane> {
        self.tabs.iter_mut().flat_map(|t| t.panes.values_mut()).chain(self.files.editors.panes.values_mut())
    }

    pub fn tree_mut(&mut self) -> Option<&mut crate::tree::Tree> {
        self.files.tree.as_mut()
    }

    pub fn label(&self) -> String {
        self.name.clone().unwrap_or_else(|| {
            self.cwd
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "space".to_string())
        })
    }

    pub fn tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active_tab)
    }

    pub fn tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active_tab)
    }
}

impl App {
    pub fn space(&self) -> Option<&Space> {
        self.spaces.get(self.active)
    }

    pub fn space_mut(&mut self) -> Option<&mut Space> {
        self.spaces.get_mut(self.active)
    }

    pub fn tab(&self) -> Option<&Tab> {
        self.space()?.tab()
    }

    pub fn tab_mut(&mut self) -> Option<&mut Tab> {
        self.space_mut()?.tab_mut()
    }

    /// The active space's file block.
    pub fn files(&self) -> Option<&Files> {
        self.space().map(|s| &s.files)
    }

    pub fn files_mut(&mut self) -> Option<&mut Files> {
        self.space_mut().map(|s| &mut s.files)
    }

    /// The active space's tree, while it is open there.
    pub fn tree(&self) -> Option<&crate::tree::Tree> {
        self.files()?.tree.as_ref()
    }

    pub fn tree_mut(&mut self) -> Option<&mut crate::tree::Tree> {
        self.files_mut()?.tree.as_mut()
    }

    /// The active space's block is open and shows one of its editors in its content part, not the preview over them.
    pub fn block_shows_editor(&self) -> bool {
        self.files().is_some_and(|f| !f.over) && self.block_holds_editor()
    }

    /// The active space's block is open and holds an editor, shown or under the preview: it keeps an editor's width.
    pub fn block_holds_editor(&self) -> bool {
        self.files().is_some_and(|f| f.tree.is_some() && f.editors.layout.is_some())
    }

    /// The block has a preview part: File preview is on, or the preview was opened over what the block shows.
    pub fn preview_shown(&self) -> bool {
        self.cfg.preview || self.files().is_some_and(|f| f.over)
    }

    /// The pane the keys, a paste and the pane's search reach: the block's focused editor while the keys are there,
    /// else the active tab's focused pane.
    pub(super) fn key_pane(&self) -> Option<PaneId> {
        match self.focus {
            super::Focus::Content => self.files()?.editors.layout.as_ref().map(Layout::focused),
            // nerd's own editor is no pane: nothing typed or pasted there may reach one.
            super::Focus::Edit => None,
            _ => self.tab().map(|t| t.layout.focused()),
        }
    }

    pub(super) fn key_pane_mut(&mut self) -> Option<&mut Pane> {
        let id = self.key_pane()?;
        self.shown_pane_mut(id)
    }

    /// The pane is one of a space's block editors.
    pub(super) fn in_block(&self, id: PaneId) -> bool {
        matches!(self.locate(id), Some(Place::Files(_)))
    }

    /// The active space's tree and preview take the whole screen.
    pub fn tree_zoom(&self) -> bool {
        self.files().is_some_and(|f| f.zoom)
    }

    pub(super) fn set_tree_zoom(&mut self, on: bool) {
        if let Some(f) = self.files_mut() {
            f.zoom = on;
        }
    }

    /// Every pane nerd runs, the block editors included: only for the app's own lifecycle (pump, spawn answers,
    /// probes, states, exits, handover, dumps, theme), never for who may reach a pane.
    pub fn all_panes(&self) -> impl Iterator<Item = &Pane> {
        self.spaces.iter().flat_map(Space::all_panes)
    }

    pub fn all_panes_mut(&mut self) -> impl Iterator<Item = &mut Pane> {
        self.spaces.iter_mut().flat_map(Space::all_panes_mut)
    }

    /// The panes in tabs: the only ones mail, `nerd agents`, the sidebar, Search and plugins may reach.
    pub fn tab_panes(&self) -> impl Iterator<Item = &Pane> {
        self.spaces.iter().flat_map(Space::tab_panes)
    }

    /// A pane the screen shows: in the active tab, or an editor in the active space's block. The mouse acts only on these.
    pub(super) fn shown_pane(&self, id: PaneId) -> Option<&Pane> {
        let sp = self.space()?;
        sp.tab().and_then(|t| t.panes.get(&id)).or_else(|| sp.files.editors.panes.get(&id))
    }

    pub(super) fn shown_pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        let Space { tabs, active_tab, files, .. } = self.spaces.get_mut(self.active)?;
        tabs.get_mut(*active_tab).and_then(|t| t.panes.get_mut(&id)).or_else(|| files.editors.panes.get_mut(&id))
    }

    /// A pane by id wherever it lives, the block included; who may reach it is the caller's to ask of `tab_panes`.
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.spaces.iter().find_map(|sp| sp.tabs.iter().find_map(|t| t.panes.get(&id)).or_else(|| sp.files.editors.panes.get(&id)))
    }

    /// A pane by id across every workspace and tab: output arrives from a thread that knows nothing about the layout.
    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.spaces.iter_mut().find_map(|sp| {
            let Space { tabs, files, .. } = sp;
            tabs.iter_mut().find_map(|t| t.panes.get_mut(&id)).or_else(|| files.editors.panes.get_mut(&id))
        })
    }

    /// Jump to a pane wherever it is: workspace, tab, focus.
    pub fn go_to(&mut self, space: usize, tab: usize, pane: PaneId) {
        if space < self.spaces.len() {
            self.active = space;
            if let Some(sp) = self.space_mut() {
                if tab < sp.tabs.len() {
                    sp.active_tab = tab;
                }
                if let Some(t) = sp.tab_mut() {
                    t.layout.focus(pane);
                }
            }
            self.dirty = true;
        }
    }

    /// Takes a pane out wherever it sits. The tab's last pane closes the tab, which cascades
    /// to the workspace if it was the last tab too.
    /// `exit`: how its process left, when that is why; other callers log their own cause.
    pub(super) fn drop_pane(&mut self, id: PaneId, exit: Option<&str>) {
        if self.run.as_ref().is_some_and(|r| r.pane == id) {
            self.run = None;
            self.run_zoom = false;
        }
        self.run_widths.retain(|p, _| *p != id);
        let (si, ti) = match self.locate(id) {
            None => return,
            Some(Place::Tab(si, ti)) => (si, ti),
            // A block editor closes with its editor and never takes the space down.
            Some(Place::Files(si)) => {
                if let Some(how) = exit {
                    self.editor_left(id, how);
                    crate::log::info(&format!("pane {id} closed: its process left ({how})"));
                }
                self.spaces[si].files.editors.remove(id);
                self.forget_closed_panes();
                self.dirty = true;
                return;
            }
        };
        // A pane whose own process was a command - an agent launched as the pane itself -
        // goes back to a prompt instead of taking the tab down with it. Quitting the agent
        // is not closing the window, and the human who does it expects the shell back.
        if self.reshell_pane(si, ti, id, exit) {
            self.dirty = true;
            return;
        }
        if let Some(how) = exit
            && self.holds_the_block(id)
        {
            self.editor_left(id, how);
            // A shell put here that left at once (an rc file that exits, say) is not replaced again: the pane stays.
            if self.shells_in_place.get(&id).is_some_and(|at| at.elapsed() < super::editor::START) {
                crate::log::warn(&format!("pane {id}: the shell put in place of the space's last pane left at once ({how}); the pane stays"));
                self.add_notice(format!("pane {id}: its shell left at once ({how}); the space stays open for its editors"));
            } else {
                let bell = self.bell.clone();
                self.shell_in_place(id, |new, ps| Pty::spawn(new, &shell_argv(), &ps.cwd, ps.cols, ps.rows, bell, &ps.isolation));
            }
            self.forget_closed_panes();
            self.dirty = true;
            return;
        }
        if let Some(how) = exit {
            self.editor_left(id, how);
            crate::log::info(&format!("pane {id} closed: its process left ({how})"));
        }
        let tab = &mut self.spaces[si].tabs[ti];
        if tab.layout.pane_count() > 1 {
            tab.layout.close(id);
            tab.panes.remove(&id);
        } else {
            self.close_tab(si, ti);
        }
        self.forget_closed_panes();
        self.dirty = true;
    }

    /// The owner's last keys into panes that are gone no longer hold anything.
    fn forget_closed_panes(&mut self) {
        let live: std::collections::HashSet<PaneId> = self.all_panes().map(|p| p.id).collect();
        self.mail.owner_typed.retain(|p, _| live.contains(p));
        self.shells_in_place.retain(|p, _| live.contains(p));
        self.editors.forget(&live);
    }

    /// Puts a shell back into a pane whose process was something else, or ended of a forced quit's signal. Returns false
    /// for a pane that was already the shell - that one closes, as a shell always has.
    fn reshell_pane(&mut self, si: usize, ti: usize, id: PaneId, exit: Option<&str>) -> bool {
        let shell = user_shell();
        let bell = self.bell.clone();
        let signalled = exit.is_some() && self.left_of_the_signal(id);
        let panes = &mut self.spaces[si].tabs[ti].panes;
        let Some(old) = panes.remove(&id) else { return false };
        // A shell for a pane still starting would reuse an id with the broker's reply in flight; an editor pane closes with its editor.
        if !(signalled || pane_was_a_command(&old.argv, &shell) && !super::editor::started_editor(&old.argv)) || old.pty.starting() {
            panes.insert(id, old);
            return false;
        }
        // The old pty's Drop asks the broker to kill this id, and the broker keys panes by id
        // alone: it has to be gone before the new shell exists, or the kill lands on the shell
        // we just started. That is how the first attempt at this closed the tab anyway.
        let Pane { mut term, cwd, label, isolation, pty, mut cut, awaited, .. } = old;
        if let Some(c) = &mut cut {
            c.afresh();
        }
        term.modes_off();
        let (cols, rows) = (pty.cols, pty.rows);
        drop(pty);
        let pty = match Pty::spawn(id, &shell_argv(), &cwd, cols, rows, bell, &isolation) {
            Ok(pty) => pty,
            Err(e) => {
                crate::log::error(&format!("pane {id}: the shell would not start after the command left: {e}"));
                return false;
            }
        };
        let how = exit.map(|h| format!(" ({h})")).unwrap_or_default();
        let what = if signalled { "its process ended of the signal" } else { "the command left" };
        crate::log::info(&format!("pane {id}: {what}{how}, the shell is back"));
        crate::hook::clear_state(id);
        // The screen is kept: what the agent printed is still worth reading above the prompt.
        self.spaces[si].tabs[ti].panes.insert(id, Pane { label, isolation, cut, awaited, ..Pane::new(id, term, pty, cwd, shell_argv()) });
        true
    }

    /// The space's last pane left on its own while its block holds editors: a fresh shell under a new id takes its
    /// place, so the space and the editors' unsaved text stay. When no shell starts, the pane stays as it was, with a notice.
    pub(super) fn shell_in_place(&mut self, id: PaneId, spawn: impl FnOnce(PaneId, &PaneSnapshot) -> std::io::Result<Pty>) {
        let Some(ps) = self.pane(id).map(pane_snapshot) else { return };
        let new = self.alloc_id();
        match spawn(new, &ps) {
            Ok(pty) => {
                if self.restarted(id, new, pty, None, argv_name(&shell_argv())) {
                    self.shells_in_place.insert(new, Instant::now());
                    crate::log::info(&format!("pane {id}: the space's last pane left while its file block holds editors; a shell took its place as pane {new}"));
                }
            }
            Err(e) => {
                crate::log::error(&format!("pane {id}: the space's last pane left and no shell would start in its place: {e}"));
                self.add_notice(format!("pane {id}: the shell would not start again: {e}; the space stays open for its editors"));
            }
        }
    }

    /// The only pane of its space's only tab, in a space whose file block holds editors: closing it would take them too.
    pub(super) fn holds_the_block(&self, id: PaneId) -> bool {
        let Some((si, ti)) = self.locate(id).and_then(Place::tab) else { return false };
        let sp = &self.spaces[si];
        sp.tabs.len() == 1 && sp.tabs[ti].layout.pane_count() == 1 && !sp.files.editors.panes.is_empty()
    }

    /// A notice after the one already shown, which it does not hide.
    fn add_notice(&mut self, n: String) {
        self.notice = Some(match self.notice.take() {
            Some(before) => format!("{before}; {n}"),
            None => n,
        });
    }

    /// The pane's program stops and its shell starts again, under a new id: the broker keys exit
    /// notices by id, and the old program's arrives after the kill. False: no such pane, or still starting.
    pub(crate) fn restart_pane(&mut self, id: PaneId) -> bool {
        // A block editor is never given a shell.
        let Some((si, ti)) = self.locate(id).and_then(Place::tab) else { return false };
        let Some(old) = self.spaces[si].tabs[ti].panes.get(&id) else { return false };
        if old.pty.starting() {
            return false;
        }
        let ps = pane_snapshot(old);
        let agent = old.agent.clone();
        let new = self.alloc_id();
        let mut pty = match Pty::spawn(new, &shell_argv(), &ps.cwd, ps.cols, ps.rows, self.bell.clone(), &ps.isolation) {
            Ok(pty) => pty,
            Err(e) => {
                crate::log::error(&format!("pane {id}: the shell would not start again: {e}"));
                self.notice = Some(format!("{}: the shell would not start again: {e}", ps.label.clone().unwrap_or_else(|| format!("pane {id}"))));
                return false;
            }
        };
        // Nobody else holds the session: nerd just stopped its holder.
        let session = ps.session().filter(|(a, _)| crate::agents::get(a).as_ref().is_some_and(crate::hook::resume_confirmed));
        let launch = super::lifecycle::restart_command(&ps.argv, session.as_ref().map(|(a, sid)| (a.as_str(), sid.as_str())), agent.as_deref());
        if let Some(line) = launch.as_deref().and_then(super::lifecycle::restore_line) {
            pty.write(line.as_bytes());
        }
        let command = argv_name(launch.as_deref().unwrap_or(&shell_argv()));
        let done = self.restarted(id, new, pty, session, command);
        if done {
            crate::log::info(&format!("pane {id}: restarted by the owner as pane {new}"));
        }
        done
    }

    /// Pane `id` becomes pane `new` in the same place, with `pty` and what it keeps of the old one.
    pub(super) fn restarted(&mut self, id: PaneId, new: PaneId, pty: Pty, agent_session: Option<(String, String)>, command: String) -> bool {
        let Some((si, ti)) = self.locate(id).and_then(Place::tab) else { return false };
        let Some(old) = self.spaces[si].tabs[ti].panes.remove(&id) else { return false };
        // The old pty drops here: the broker kills its program.
        let Pane { mut term, cwd, label, isolation, .. } = old;
        term.modes_off();
        let pane = Pane { label, isolation, command, awaited: agent_session.clone(), agent_session, ..Pane::new(new, term, pty, cwd, shell_argv()) };
        let tab = &mut self.spaces[si].tabs[ti];
        tab.panes.insert(new, pane);
        tab.layout.replace(id, new);
        let moved: Vec<String> = self.mail.msgs.iter().filter(|m| m.to.pane() == Some(id)).map(|m| m.id.clone()).collect();
        for m in moved {
            self.mail.update(&m, |m| {
                if let crate::mail::Party::Pane { pane, .. } = &mut m.to {
                    *pane = Some(new);
                }
            });
        }
        if self.run.as_ref().is_some_and(|r| r.pane == id) {
            self.run = None;
            self.run_zoom = false;
        }
        self.run_widths.remove(&id);
        self.mail.owner_typed.remove(&id);
        crate::hook::clear_state(id);
        self.dirty = true;
        true
    }

    /// Where a pane lives: a tab or a space's file block, in any space, not just the open one.
    pub(super) fn locate(&self, id: PaneId) -> Option<Place> {
        self.spaces.iter().enumerate().find_map(|(si, sp)| match sp.tabs.iter().position(|t| t.panes.contains_key(&id)) {
            Some(ti) => Some(Place::Tab(si, ti)),
            None => sp.files.editors.panes.contains_key(&id).then_some(Place::Files(si)),
        })
    }

    pub(super) fn pane_screen(&self, id: PaneId) -> Option<crate::term::Screen<'_>> {
        self.pane(id).map(|p| p.term.screen())
    }

    /// Snapshot for restoring; no environment or scrollback — secrets can end up in either, and history already lives in the transcript.
    pub fn snapshot(&self) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            version: 2,
            active_space: self.active,
            spaces: self
                .spaces
                .iter()
                .map(|sp| SpaceSnapshot {
                    name: sp.name.clone(),
                    cwd: sp.cwd.clone(),
                    active_tab: sp.active_tab,
                    isolation_new: sp.isolation_new.clone(),
                    tabs: sp
                        .tabs
                        .iter()
                        .map(|t| TabSnapshot {
                            name: t.name.clone(),
                            layout: t.layout.snapshot(),
                            focused: t.layout.focused(),
                            isolation_new: t.isolation_new.clone(),
                            panes: t.panes.values().map(pane_snapshot).collect(),
                        })
                        .collect(),
                    files: files_snapshot(&sp.files),
                })
                .collect(),
        }
    }

    /// Menu for a workspace; contents depend on whether it's a repo and whether it's a linked worktree.
    /// Moves a space to another place in the list; the active one stays active.
    pub fn move_space(&mut self, from: usize, to: usize) {
        if from == to || from >= self.spaces.len() || to >= self.spaces.len() {
            return;
        }
        let sp = self.spaces.remove(from);
        self.spaces.insert(to, sp);
        self.active = moved_index(self.active, from, to);
        self.dirty = true;
    }

    /// The spaces in the order the sidebar lists them, the ones scrolled out of view included.
    pub(super) fn space_order(&self) -> Vec<usize> {
        let listed: Vec<usize> = self.view.sidebar_order.iter().filter_map(|r| if let SidebarSel::Space(i) = r { Some(*i) } else { None }).collect();
        if listed.is_empty() { self.view.hits.sidebar_spaces.iter().map(|(_, i)| *i).collect() } else { listed }
    }

    /// The space drawn right above (`-1`) or below (`1`) this one, as the sidebar shows them.
    pub(super) fn space_neighbour(&self, index: usize, step: isize) -> Option<usize> {
        let order = self.space_order();
        let at = order.iter().position(|i| *i == index)?;
        order.get(at.checked_add_signed(step)?).copied()
    }

    /// Gives a shown pane the keys: a block editor takes them into the block, a tab pane into the panes.
    pub(super) fn focus_pane(&mut self, id: PaneId) {
        if self.files_mut().and_then(|f| f.editors.layout.as_mut()).is_some_and(|l| l.focus(id)) {
            self.focus = super::Focus::Content;
            return;
        }
        if let Some(t) = self.tab_mut() {
            t.layout.focus(id);
        }
        if self.focus == super::Focus::Content {
            self.focus = super::Focus::Panes;
        }
    }

    /// New workspace: a folder plus one tab with a shell.
    pub fn open_space(&mut self, cwd: PathBuf) {
        self.learn_repo(&cwd);
        if let Some(pane) = self.spawn_pane(cwd.clone(), shell_argv(), crate::policy::Isolation::default()) {
            let layout = Layout::new(pane.id);
            let mut panes = HashMap::new();
            panes.insert(pane.id, pane);
            self.spaces.push(Space {
                name: None,
                cwd,
                tabs: vec![Tab { name: None, layout, panes, isolation_new: None }],
                active_tab: 0,
                isolation_new: None,
                files: Files::default(),
            });
            self.active = self.spaces.len() - 1;
            self.dirty = true;
        }
    }

    pub(super) fn close_space(&mut self, i: usize) {
        if i >= self.spaces.len() {
            return;
        }
        self.spaces.remove(i);
        self.forget_closed_panes();
        // Closed to the left of the active one: it shifted by one, it didn't stay put.
        if i < self.active {
            self.active -= 1;
        }
        // No workspaces left: detach the client; the next one brings its own folder (see `daemon`).
        if self.spaces.is_empty() {
            self.active = 0;
            self.quit = Some("the last space closed; detached");
        } else {
            self.active = self.active.min(self.spaces.len() - 1);
        }
    }

    pub(super) fn close_tab(&mut self, si: usize, i: usize) {
        let Some(sp) = self.spaces.get_mut(si) else { return };
        if i >= sp.tabs.len() {
            return;
        }
        if sp.tabs.len() == 1 {
            self.close_space(si);
            return;
        }
        sp.tabs.remove(i);
        if i < sp.active_tab {
            sp.active_tab -= 1;
        }
        sp.active_tab = sp.active_tab.min(sp.tabs.len() - 1);
        self.forget_closed_panes();
    }
}

/// What a snapshot keeps of a pane.
fn pane_snapshot(p: &Pane) -> PaneSnapshot {
    let session = p.agent_session.as_ref().or(p.cut.as_ref().map(|c| &c.session)).or(p.awaited.as_ref());
    PaneSnapshot {
        id: p.id,
        cwd: p.cwd.clone(),
        argv: p.argv.clone(),
        label: p.label.clone(),
        agent: session.map_or_else(crate::session::default_agent, |s| s.0.clone()),
        agent_session: session.map(|s| s.1.clone()),
        title: p.term.clean_title().map(str::to_string),
        cols: p.pty.cols,
        rows: p.pty.rows,
        isolation: p.isolation.clone(),
    }
}

/// What a snapshot keeps of the block: the tree as it was left, and its editors for an Update, which a restart leaves out.
fn files_snapshot(f: &Files) -> crate::session::FilesSnapshot {
    let e = &f.editors;
    crate::session::FilesSnapshot {
        tree: f.tree.as_ref().map(|t| {
            let (root, selected) = t.kept();
            crate::session::TreeSnapshot { root, selected }
        }),
        folded: f.folded,
        layout: e.layout.as_ref().map(Layout::snapshot),
        focused: e.layout.as_ref().map_or(0, Layout::focused),
        panes: e.panes.values().map(pane_snapshot).collect(),
        opened: e.opened.iter().map(|(id, paths)| (*id, paths.iter().cloned().collect())).collect(),
        shown: e.shown.iter().map(|(id, p)| (*id, p.clone())).collect(),
    }
}

/// Where the item at `i` ends up after the one at `from` moves to `to`.
fn moved_index(i: usize, from: usize, to: usize) -> usize {
    if i == from {
        to
    } else if from < i && i <= to {
        i - 1
    } else if to <= i && i < from {
        i + 1
    } else {
        i
    }
}

#[cfg(test)]
mod move_tests {
    #[test]
    fn every_other_space_keeps_its_identity() {
        for (from, to) in [(0, 3), (3, 0), (1, 2), (2, 1)] {
            let mut v = vec!['a', 'b', 'c', 'd'];
            let before = v.clone();
            let x = v.remove(from);
            v.insert(to, x);
            for i in 0..4 {
                assert_eq!(v[super::moved_index(i, from, to)], before[i], "{from}->{to}: item {i}");
            }
        }
    }
}
