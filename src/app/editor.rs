//! The file block's editors: a text file opened in the tree goes to an editor nerd started beside the tree, as a
//! request on that editor's channel, or into a new editor there; a selection only shows it in the preview. nerd never
//! types into an editor, and asks each one which of its files have unsaved changes, for `✎`.

use std::os::fd::RawFd;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};

use super::*;
use super::commands::CONTROL_NAME;
use crate::esock::{Answer, Channel, Hello, Said, Wire};

/// Marks a pane nerd started as an editor; `editor_kind` reads it back from the pane's argv, which outlives an Update.
const MARKER: &str = "nerd-editor";
const SH: &str = "exec \"$@\"";
// ceiling: fish's form is unverified (no fish on the Mac it was written on); the way past is a live check under fish.
const FISH: &str = "exec $argv[2..-1]";
/// An editor pane that leaves with an error this soon did not start, one not connected by then did not connect, and a
/// connection waiting for its pane's pid this long is closed.
pub(super) const START: Duration = Duration::from_secs(2);
/// A request unanswered this long is given up, so the next one may go.
const ANSWER: Duration = Duration::from_secs(2);
/// How often an editor that holds files is asked which of them have unsaved changes.
const STATUS: Duration = Duration::from_secs(1);
/// Connections waiting for their pane's pid at once.
const HELD: usize = 8;
pub(super) const ACCOUNT: &str = "Open in editor: not in a tab set to another account";
const WIDER: &str = "Editing here is off: this editor has wider access than this tab. Use Open in new editor pane.";
const NARROWER: &str = "Not opened: the editor has wider access than the pane this path is in. Open the file from the tree.";
const READ_ONLY: &str = "opened read-only: it has a swap file (another vim, or one that crashed)";
/// Where nvim and vim are looked for in place of an editor nerd does not support.
const DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];
/// Agents whose hooks name the files they change; a change by any other is seen by its file's time of change.
const NAMING: &[&str] = &["claude"];
/// How long after a hook named a file its time of change is left to the hook: two looks of the probe, and slack.
const HOOKED: Duration = Duration::from_secs(5);
/// How long after the person's key their editor's save may still reach the disk.
const SAVE: Duration = Duration::from_millis(500);

/// A look of the probe at a file a block editor holds.
#[derive(Clone, Debug)]
struct Seen {
    /// The file's time of change.
    changed: std::time::SystemTime,
    /// When the probe looked.
    looked: std::time::SystemTime,
    /// The working agent a change this look found is told of at the next look, unless a hook names the file by then.
    due: Option<String>,
}

/// The notice that a file a block editor holds changed; nerd sends the editor nothing. `hook`: the agent's hook named the
/// file; else only its time of change said so, while that agent worked.
fn changed_line(file: &Path, agent: &str, editor: &str, hook: bool) -> String {
    let name = file.file_name().unwrap_or(file.as_os_str()).to_string_lossy();
    let how = if hook { format!("was changed by {agent}") } else { format!("changed on disk while {agent} was working") };
    format!("{name} {how}; {editor} may still show the old text until you reload it with :e")
}

/// An agent as people know it: its manifest's title, else its name.
fn agent_title(name: Option<&str>) -> String {
    name.map_or_else(|| "an agent".into(), |n| crate::agents::get(n).map_or_else(|| n.to_string(), |m| m.title))
}

/// Where Ctrl+click on `link` goes when it names a file that exists and is text: that file, and its line.
fn link_file(link: &crate::links::Link, cwd: &Path) -> Option<(PathBuf, Option<u32>)> {
    let crate::links::Link::Path { path, line } = link else { return None };
    let file = crate::links::resolve_path(path, cwd);
    crate::preview::file_is_text(&file).then_some((file, *line))
}

/// Whether the path still names the socket nerd bound there, not a link or another socket put in its place.
fn same_node((path, dev, ino): &(PathBuf, u64, u64)) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == (*dev, *ino))
}

/// The editors nerd starts: nvim, and vim, which vi is on macOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditorKind {
    Nvim,
    Vim,
}

impl EditorKind {
    fn wire(self) -> Wire {
        match self {
            EditorKind::Nvim => Wire::Msgpack,
            EditorKind::Vim => Wire::Json,
        }
    }

    /// What makes the editor connect to the editor socket as it starts.
    fn bootstrap(self) -> Vec<String> {
        let words: &[&str] = match self {
            EditorKind::Nvim => &["--cmd", crate::esock::NVIM_BOOT],
            EditorKind::Vim => &["--cmd", crate::esock::VIM_FN, "--cmd", crate::esock::VIM_BOOT],
        };
        words.iter().map(|w| w.to_string()).collect()
    }
}

fn base(word: &str) -> &str {
    std::path::Path::new(word).file_name().and_then(|n| n.to_str()).unwrap_or(word)
}

pub(super) fn kind_of(word: Option<&str>) -> Option<EditorKind> {
    match word.map(base) {
        Some("nvim") => Some(EditorKind::Nvim),
        Some("vi" | "vim") => Some(EditorKind::Vim),
        _ => None,
    }
}

/// The editor pane's argv: the user's login shell execs the editor, the path an argument and never shell text; with
/// `channel` the editor also connects back to the editor socket.
// ceiling: the setting is split on whitespace, so one argument cannot hold a space; the way past is a list form of the key.
pub(super) fn editor_argv(shell: &str, setting: &str, line: Option<u32>, path: &str, channel: bool) -> Vec<String> {
    let mut words: Vec<String> = setting.split_whitespace().map(String::from).collect();
    if channel && let Some(kind) = kind_of(words.first().map(String::as_str)) {
        words.splice(1..1, kind.bootstrap());
    }
    let tail = match line {
        Some(n) => vec![format!("+{n}"), path.to_string()],
        None => vec![path.to_string()],
    };
    let head: Vec<&str> = match base(shell) {
        "zsh" | "bash" | "sh" | "ksh" | "dash" => vec![shell, "-l", "-i", "-c", SH],
        "fish" => vec![shell, "-l", "-i", "-c", FISH],
        // ceiling: any other shell gives the editor /bin/sh's PATH, not the profile's; the way past is that shell's own form here.
        _ => vec!["/bin/sh", "-c", SH],
    };
    head.into_iter().map(String::from).chain([MARKER.to_string()]).chain(words).chain(tail).collect()
}

/// Where `editor_argv` put the marker in a pane's argv; the editor's first word follows it.
fn marker(argv: &[String]) -> Option<usize> {
    let at = |i: usize| argv.get(i).map(String::as_str);
    let marker = if at(1) == Some("-l") && at(2) == Some("-i") && at(3) == Some("-c") && matches!(at(4), Some(SH | FISH)) {
        5
    } else if at(0) == Some("/bin/sh") && at(1) == Some("-c") && at(2) == Some(SH) {
        3
    } else {
        return None;
    };
    (at(marker) == Some(MARKER)).then_some(marker)
}

/// The kind of editor a pane's argv starts; None for a pane `editor_argv` did not build, or one an older build
/// started with an editor this one does not support.
pub(super) fn editor_kind(argv: &[String]) -> Option<EditorKind> {
    marker(argv).and_then(|m| kind_of(argv.get(m + 1).map(String::as_str)))
}

/// An editor pane of any kind: it closes with its editor.
pub(super) fn started_editor(argv: &[String]) -> bool {
    marker(argv).is_some()
}

/// The editor pane to start: `setting`, else vi; one nerd does not support gives way to nvim when `find` finds it, else
/// vim, and the notice says so. Only Open in new editor pane beside an editor left from before reaches it with nerd's editor on.
pub(super) fn editor_setting(setting: &str, find: impl Fn(&str) -> Option<PathBuf>) -> (String, Option<String>) {
    let s = if setting.trim().is_empty() { "vi" } else { setting };
    let word = s.split_whitespace().next().unwrap_or_default();
    if kind_of(Some(word)).is_some() {
        return (s.to_string(), None);
    }
    let (name, path) = match find("nvim") {
        Some(p) => ("nvim", p),
        None => ("vim", find("vim").unwrap_or_else(|| "vim".into())),
    };
    (path.to_string_lossy().into_owned(), Some(format!("the editor {word} is not supported; using {name}")))
}

fn found(name: &str) -> Option<PathBuf> {
    DIRS.iter().map(|d| std::path::Path::new(d).join(name)).find(|p| p.is_file())
}

/// Where the tree's selection is, and whether it shows as a diff: what tells a person's act that moved it.
pub(super) fn tree_at(t: &crate::tree::Tree) -> Option<(PathBuf, bool)> {
    t.selection().map(|w| (w.path, w.diff))
}

/// The editor's own word in a pane's argv, without its folder: what the lines about it name.
fn editor_word(argv: &[String]) -> Option<&str> {
    marker(argv).and_then(|m| argv.get(m + 1)).map(|w| base(w))
}

/// Why the editor socket is off, as the line on top of the preview: its path is `len` bytes, binding it said `err`.
pub(crate) fn off_line(len: usize, err: &str) -> String {
    if len >= crate::esock::SUN_PATH {
        format!("Editing is off: nerd's editor socket path is {len} bytes, macOS allows {}. Use a shorter NERD_STATE_DIR, then restart nerd.", crate::esock::SUN_PATH - 1)
    } else {
        format!("Editing is off: nerd could not create its editor socket ({err}). Restart nerd; the log has details.")
    }
}

/// Why a connected editor's channel is gone, or why it never came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    Ended,
    NotConnected,
}

/// The line on top of the preview while editor `word` cannot take a file: the socket is `off`, or its channel is
/// `lost` (one that is neither connected nor `waiting`, as after an Update, never connected); None while it is
/// connected, or still starting and the file waits for it.
fn unreachable_line(off: Option<&str>, connected: bool, waiting: bool, lost: Option<Lost>, word: &str) -> Option<String> {
    if connected {
        return None;
    }
    if let Some(off) = off {
        return Some(off.to_string());
    }
    if waiting {
        return None;
    }
    Some(match lost.unwrap_or(Lost::NotConnected) {
        Lost::Ended => format!("Editing is off: the connection to {word} ended. Close this editor and open the file again."),
        Lost::NotConnected => format!("{word} did not connect to nerd: close this editor and open the file again."),
    })
}

/// Whether a pane under `iso` reaches nothing one under `tab` cannot: the same files or this folder only under
/// everything, and the same network, none, anything under open, or providers that `tab` lists entry by entry.
// ceiling: two panes kept to a folder count as equal whatever their folders; the way past is to keep the folder a pane was confined to.
fn no_wider(iso: &crate::policy::Isolation, tab: &crate::policy::Isolation) -> bool {
    use crate::policy::{Files, Network};
    let files = iso.files == tab.files || (iso.files == Files::Folder && tab.files == Files::Everything);
    let network = match (&iso.network, &tab.network) {
        (Network::None, _) | (_, Network::Open) => true,
        (Network::Providers(a), Network::Providers(b)) => a.iter().all(|x| b.contains(x)),
        _ => false,
    };
    files && network
}

/// A file an editor should open.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Want {
    path: String,
    line: Option<u32>,
}

/// The request in flight to an editor: an open of this file, or the question which of these files are modified.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Flight {
    Open(PathBuf),
    Status(Vec<PathBuf>),
}

/// The editors nerd started, their channels, and the file each one should open next.
pub(super) struct Editors {
    /// When each editor pane started: an early exit says its editor did not start.
    started: HashMap<PaneId, Instant>,
    /// Editor panes not connected yet, and since when.
    waiting: HashMap<PaneId, Instant>,
    channels: HashMap<PaneId, Channel>,
    /// The latest file an editor should open, waiting behind the request in flight or for the editor to connect.
    wanted: HashMap<PaneId, Want>,
    /// The request in flight to each editor.
    inflight: HashMap<PaneId, Flight>,
    /// When each editor was last asked which of its files are modified.
    asked: HashMap<PaneId, Instant>,
    /// Editors that left that question unanswered: asked it no more until they answer anything, so at most one waits.
    quiet: std::collections::HashSet<PaneId>,
    /// Editors that can take no file: their channel ended, or never came.
    lost: HashMap<PaneId, Lost>,
    /// Connections that came before their pane's pid was known.
    held: Vec<Hello>,
    tx: Sender<Said>,
    rx: Receiver<Said>,
    /// The editor socket listens: editors started now are told to connect.
    on: bool,
    /// The socket's path with its device and inode as bound: an editor is sent there only while that is what the path names.
    node: Option<(PathBuf, u64, u64)>,
    /// Why it does not: the line on top of the preview.
    off: Option<String>,
    /// The notice that an editor is not supported was shown.
    told: bool,
    /// Unix seconds the run's first server started, handed on at an Update: an agent's change that ended before is no news.
    pub(super) since: u64,
    /// What the probe's last look saw of each file a block editor holds.
    mtimes: HashMap<PaneId, HashMap<PathBuf, Seen>>,
    /// Files an agent's hook said it changed, and when nerd read that: their time of change is that agent's.
    hooked: HashMap<PathBuf, Instant>,
    #[cfg(test)]
    refused: usize,
    /// Links Ctrl+click handed to the system.
    #[cfg(test)]
    to_system: Vec<crate::links::Link>,
    /// The files plugins were told the person chose.
    #[cfg(test)]
    chosen: Vec<PathBuf>,
}

impl Editors {
    pub(super) fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Editors {
            started: HashMap::new(),
            waiting: HashMap::new(),
            channels: HashMap::new(),
            wanted: HashMap::new(),
            inflight: HashMap::new(),
            asked: HashMap::new(),
            quiet: Default::default(),
            lost: HashMap::new(),
            held: Vec::new(),
            tx,
            rx,
            on: false,
            node: None,
            off: None,
            told: false,
            since: crate::hook::now(),
            mtimes: HashMap::new(),
            hooked: HashMap::new(),
            #[cfg(test)]
            refused: 0,
            #[cfg(test)]
            to_system: Vec::new(),
            #[cfg(test)]
            chosen: Vec::new(),
        }
    }

    pub(super) fn forget(&mut self, live: &std::collections::HashSet<PaneId>) {
        self.started.retain(|p, _| live.contains(p));
        self.waiting.retain(|p, _| live.contains(p));
        self.channels.retain(|p, _| live.contains(p));
        self.wanted.retain(|p, _| live.contains(p));
        self.inflight.retain(|p, _| live.contains(p));
        self.asked.retain(|p, _| live.contains(p));
        self.quiet.retain(|p| live.contains(p));
        self.lost.retain(|p, _| live.contains(p));
        self.mtimes.retain(|p, _| live.contains(p));
    }

    /// Editor `id`'s files as the time-of-change check last saw them, for the next build.
    pub(super) fn looks(&self, id: PaneId) -> Vec<crate::session::Look> {
        let hooked = |f: &PathBuf| self.hooked.get(f).map(|at| at.elapsed()).filter(|e| *e < HOOKED).map(|e| e.as_millis() as u64);
        let seen = self.mtimes.get(&id).into_iter().flatten();
        seen.map(|(f, s)| crate::session::Look { file: f.clone(), changed: s.changed, looked: s.looked, due: s.due.clone(), hooked_ms: hooked(f) }).collect()
    }

    /// What the build before saw of editor `id`'s files: a change it saw, and a hook's word on it, still count.
    pub(super) fn adopt_looks(&mut self, id: PaneId, looks: &[crate::session::Look]) {
        for l in looks {
            if let Some(at) = l.hooked_ms.and_then(|ms| Instant::now().checked_sub(Duration::from_millis(ms))) {
                self.hooked.insert(l.file.clone(), at);
            }
            self.mtimes.entry(id).or_default().insert(l.file.clone(), Seen { changed: l.changed, looked: l.looked, due: l.due.clone() });
        }
    }

    /// The pane's channel for the next build: a descriptor that survives exec, and the id its next request takes.
    pub(super) fn handover(&mut self, id: PaneId) -> std::io::Result<(Option<RawFd>, u32)> {
        match self.channels.get_mut(&id) {
            Some(c) => Ok((Some(c.export_fd()?), c.next())),
            None => Ok((None, 0)),
        }
    }
}

impl App {
    /// The update's exec failed: the channels' copies made for the next build are closed.
    pub fn handover_failed(&mut self) {
        for c in self.editors.channels.values_mut() {
            c.unexport();
        }
        // The update stopped the plugins for good; this build goes on, and so do they.
        self.plugins.autostart = true;
    }

    /// Editors connect to `listener` from now on.
    pub fn listen_editors(&mut self, bound: crate::esock::Bound) {
        self.editors.node = bound.node;
        crate::esock::listen(bound.listener, self.editors.tx.clone(), self.bell.clone());
        self.editors.on = true;
    }

    /// The editor socket did not bind at `path`: editing is off, and the preview says why.
    pub fn editors_off(&mut self, path: &std::path::Path, e: &std::io::Error) {
        self.editors.off = Some(off_line(path.as_os_str().len(), &e.to_string()));
    }

    /// An SVG by Open in editor or ⌥+E, a text file `open_chosen` routed, or Open in new editor pane (`new`): into the
    /// editor `block_target` picks, or a new one when the block has none; `new` puts another under the focused one.
    pub(super) fn open_in_editor(&mut self, path: PathBuf, line: Option<u32>, new: bool) {
        if self.nerd_editor() && !new {
            let path = std::path::absolute(&path).unwrap_or(path);
            if path.to_string_lossy().chars().any(char::is_control) {
                self.notice = Some(CONTROL_NAME.into());
                return;
            }
            self.edit_open(path, line);
            return;
        }
        self.set_tree_zoom(false);
        let path = std::path::absolute(&path).unwrap_or(path).to_string_lossy().into_owned();
        if let Some(no) = self.refused(&path, new) {
            self.notice = Some(no.into());
            return;
        }
        let target = if new { None } else { self.block_target(Path::new(&path)) };
        let id = match target {
            Some(id) => {
                if let Some(why) = self.unreachable(id) {
                    self.cover(Some(why));
                    return;
                }
                self.send_open(id, &path, line);
                id
            }
            None => match self.block_editor(&path, line) {
                Some(id) => id,
                None => return,
            },
        };
        self.uncover();
        self.focus_pane(id);
        self.dirty = true;
        self.file_chosen(path.into());
    }

    /// Why absolute `path` can open in no editor of the active space's block: a control character in its name, or a tab
    /// set to another account where a new editor would have to start.
    fn refused(&self, path: &str, new: bool) -> Option<&'static str> {
        if path.chars().any(char::is_control) {
            return Some(CONTROL_NAME);
        }
        let account = matches!(self.block_isolation(self.active).files, crate::policy::Files::Account(_));
        (account && (new || self.block_target(Path::new(path)).is_none())).then_some(ACCOUNT)
    }

    /// A file the person opened: plugins hear of it, never of one a selection showed.
    pub(super) fn file_chosen(&mut self, path: PathBuf) {
        #[cfg(test)]
        self.editors.chosen.push(path.clone());
        self.plugins.emit(crate::plugins::Event::FileChosen { path });
    }

    /// After an act of the person's in the tree (a key, a click, the wheel, typing or a paste in the filter): a selection
    /// it moved shows in the preview. Reloads and git's marks never come here.
    pub(super) fn after_tree_act(&mut self, before: Option<(PathBuf, bool)>) {
        if self.tree().and_then(tree_at) == before {
            return;
        }
        // A file Ctrl+click showed from outside the tree, or the line it named, gives way to the selection.
        if let Some(t) = self.tree_mut() {
            t.left();
        }
        self.selection_moved();
    }

    /// Enter, a double click, Open in editor or ⌥+E on a file: once the preview worker says what it is, a text file
    /// opens in the editor and any other in the preview.
    pub(super) fn open_chosen(&mut self, path: PathBuf, line: Option<u32>) {
        let Some(f) = self.files_mut() else { return };
        f.opening = Some((path.clone(), line));
        self.preview.ask(super::lifecycle::PreviewAsk::Sort(path));
    }

    /// The person moved the tree's selection: it shows in the preview, over the block's editors, which it never touches.
    /// With File preview off nothing shows.
    pub(super) fn selection_moved(&mut self) {
        if self.cfg.preview {
            self.cover(None);
        } else if let Some(f) = self.files_mut() {
            f.over = false;
            f.unreachable = None;
        }
    }

    /// The preview worker's word on the file an explicit open waits for: text goes to the editor, anything else to the preview.
    pub(super) fn sorted(&mut self, path: PathBuf, text: bool) -> bool {
        let Some(f) = self.files_mut() else { return false };
        let Some((path, line)) = f.opening.take_if(|(p, _)| *p == path) else { return false };
        if text {
            self.open_in_editor(path, line, false);
        } else {
            self.cover(None);
            self.file_chosen(path);
        }
        self.dirty = true;
        true
    }

    /// The preview shows over an editor of the active space's block.
    pub(super) fn preview_covers_editor(&self) -> bool {
        self.files().is_some_and(|f| f.over) && self.block_holds_editor()
    }

    /// Back to editor, or Escape in the preview over it: the block's focused editor shows again and takes the keys.
    pub(super) fn back_to_editor(&mut self) {
        let Some(id) = self.files().and_then(|f| f.editors.layout.as_ref()).map(Layout::focused) else { return };
        self.set_tree_zoom(false);
        self.uncover();
        if let Some(t) = self.tree_mut() {
            t.show_rows();
        }
        self.focus_pane(id);
        self.dirty = true;
    }

    /// The preview takes the content part, over the block's editors; `why` an editor did not take a text file.
    fn cover(&mut self, why: Option<String>) {
        if let Some(f) = self.files_mut() {
            f.over = true;
            f.unreachable = why;
        }
        // At once, not at the next frame: a key in the same batch must not reach the editor no one sees.
        if self.focus == Focus::Content && self.preview_covers_editor() {
            self.focus = Focus::Tree;
        }
        self.dirty = true;
    }

    /// The block's editor takes the content part back.
    fn uncover(&mut self) {
        if let Some(f) = self.files_mut() {
            f.over = false;
            f.unreachable = None;
        }
    }

    fn off_reason(&self) -> String {
        self.editors.off.clone().unwrap_or_else(|| off_line(0, "it was not made"))
    }

    /// The active space's block editor a file goes to, of those no wider than the active tab: the one that holds it,
    /// else the focused one, else any; else the focused one, which `unreachable` turns down.
    pub(super) fn block_target(&self, path: &Path) -> Option<PaneId> {
        let e = &self.files()?.editors;
        let layout = e.layout.as_ref()?;
        let fits = |id: &PaneId| self.fits_tab(*id);
        let holds = |id: &PaneId| e.opened.get(id).is_some_and(|s| s.contains(path)) || e.shown.get(id).is_some_and(|p| p == path);
        let ids = layout.pane_ids();
        let focused = layout.focused();
        ids.iter().copied().find(|id| fits(id) && holds(id)).or_else(|| Some(focused).filter(fits)).or_else(|| ids.iter().copied().find(fits)).or(Some(focused))
    }

    /// Whether block editor `id` reaches nothing a new pane of the active tab could not.
    fn fits_tab(&self, id: PaneId) -> bool {
        self.pane(id).is_none_or(|p| no_wider(&p.isolation, &self.block_isolation(self.active)))
    }

    /// Why block editor `id` cannot take a file now; None while it can, or is still starting and the file waits for it.
    pub(super) fn unreachable(&self, id: PaneId) -> Option<String> {
        if !self.fits_tab(id) {
            let account = matches!(self.block_isolation(self.active).files, crate::policy::Files::Account(_));
            return Some(if account { ACCOUNT } else { WIDER }.into());
        }
        let off = (!self.editors.on).then(|| self.off_reason());
        let word = self.pane(id).and_then(|p| editor_word(&p.argv)).unwrap_or("the editor").to_string();
        let e = &self.editors;
        unreachable_line(off.as_deref(), e.channels.contains_key(&id), e.waiting.contains_key(&id), e.lost.get(&id).copied(), &word)
    }

    /// Open in new editor pane on the file block editor `id` shows: Split on an editor in the block.
    pub(super) fn split_editor(&mut self, id: PaneId) {
        let Some(Place::Files(si)) = self.locate(id) else { return };
        let e = &mut self.spaces[si].files.editors;
        let started_on = |p: &Pane| editor_kind(&p.argv).and(p.argv.last()).map(PathBuf::from);
        let Some(path) = e.shown.get(&id).cloned().or_else(|| e.panes.get(&id).and_then(started_on)) else { return };
        if let Some(l) = e.layout.as_mut() {
            l.focus(id);
        }
        self.open_in_editor(path, None, true);
    }

    /// A new editor in the active space's block, under its focused one, on `path`; None when none started. It gets the
    /// active tab's isolation for new panes, else the space's.
    fn block_editor(&mut self, path: &str, line: Option<u32>) -> Option<PaneId> {
        let si = self.active;
        let cwd = self.spaces.get(si)?.cwd.clone();
        let iso = self.block_isolation(si);
        // The account's wrapper runs that account's login shell instead of this argv.
        if matches!(iso.files, crate::policy::Files::Account(_)) {
            self.notice = Some(ACCOUNT.into());
            return None;
        }
        let (setting, unsupported) = editor_setting(&self.cfg.editor, found);
        // A pane that may write the state folder can put its own socket at the path: that editor gets no channel.
        // ceiling: checked when the editor starts; a socket swapped in before it connects is not seen. The way past is a descriptor handed to the editor.
        let ours = self.editors.on && (self.editors.node.as_ref().is_some_and(same_node) || cfg!(test) && self.editors.node.is_none());
        let argv = editor_argv(&user_shell(), &setting, line, path, ours);
        let pane = self.spawn_pane(cwd, argv, iso)?;
        let id = pane.id;
        let e = &mut self.spaces[si].files.editors;
        e.add(pane);
        e.opened.entry(id).or_default().insert(PathBuf::from(path));
        e.shown.insert(id, PathBuf::from(path));
        let now = Instant::now();
        self.editors.started.insert(id, now);
        if ours {
            self.editors.waiting.insert(id, now);
        } else if self.editors.on {
            crate::log::warn(&format!("pane {id}: its editor gets no channel: the editor socket's path no longer names nerd's socket"));
        } else {
            crate::log::warn(&format!("pane {id}: its editor gets no channel: the editor socket is off"));
        }
        self.tell_unsupported(unsupported);
        self.dirty = true;
        crate::log::info("block editor started");
        Some(id)
    }

    /// A new block editor's isolation: space `si`'s active tab's for new panes, else the space's; never a pane's own.
    pub(super) fn block_isolation(&self, si: usize) -> crate::policy::Isolation {
        self.isolation_for_new(si, self.spaces.get(si).map(|sp| sp.active_tab), None)
    }

    /// The notice of an editor nerd does not support, once per server.
    pub(super) fn tell_unsupported(&mut self, notice: Option<String>) {
        if let Some(n) = notice
            && !std::mem::replace(&mut self.editors.told, true)
        {
            self.notice = Some(n);
        }
    }

    /// Editor `id` should open `path`: now, or behind the request in flight, or once it connects; a newer file replaces it.
    fn send_open(&mut self, id: PaneId, path: &str, line: Option<u32>) {
        self.editors.wanted.insert(id, Want { path: path.to_string(), line });
        if let Some(Place::Files(si)) = self.locate(id) {
            self.spaces[si].files.editors.shown.insert(id, PathBuf::from(path));
        }
        self.editor_send(id);
        self.dirty = true;
    }

    /// Sends the file the editor should open, unless an open is in flight or it has not connected. An open never waits
    /// behind a question about modified files: that question is given up, and its answer passed over when it comes.
    fn editor_send(&mut self, id: PaneId) {
        let Some(c) = self.editors.channels.get_mut(&id) else { return };
        let status = matches!(self.editors.inflight.get(&id), Some(Flight::Status(_)));
        if c.sent.is_some() && !status {
            return;
        }
        let Some(w) = self.editors.wanted.remove(&id) else { return };
        c.open_file(&w.path, w.line);
        self.editors.inflight.insert(id, Flight::Open(PathBuf::from(w.path)));
        crate::log::info("file sent to the editor pane");
    }

    /// Asks editor `id`, while nothing is in flight to it or waits for it, which of the files nerd sent it are modified.
    // ceiling: only the first `ASKED` files an editor holds are asked about, so an answer fits a frame; the way past is asking in turns.
    fn ask_status(&mut self, id: PaneId) {
        self.editors.asked.insert(id, Instant::now());
        let Some(Place::Files(si)) = self.locate(id) else { return };
        let mut files = self.spaces[si].files.editors.files_of(id);
        files.truncate(crate::esock::ASKED);
        let Some(c) = self.editors.channels.get_mut(&id).filter(|c| c.sent.is_none()) else { return };
        if files.is_empty() || self.editors.wanted.contains_key(&id) || self.editors.quiet.contains(&id) {
            return;
        }
        c.ask_modified(&files.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>());
        self.editors.inflight.insert(id, Flight::Status(files));
    }

    /// The files block editor `pane` has unsaved changes in, as it last said: `✎` in the tree. True when that changed.
    fn set_modified(&mut self, pane: PaneId, files: std::collections::BTreeSet<PathBuf>) -> bool {
        let Some(Place::Files(si)) = self.locate(pane) else { return false };
        let modified = &mut self.spaces[si].files.editors.modified;
        if modified.get(&pane).map_or(files.is_empty(), |m| *m == files) {
            return false;
        }
        modified.insert(pane, files);
        true
    }

    /// Connections, answers and ends from the editor socket; requests given up; editors that did not connect.
    pub fn tick_editor(&mut self) -> bool {
        let mut changed = false;
        let mut hellos = std::mem::take(&mut self.editors.held);
        let said: Vec<Said> = self.editors.rx.try_iter().collect();
        for s in said {
            match s {
                Said::Hello(h) => hellos.push(h),
                Said::Reply { pane, conn, id, result } => changed |= self.editor_reply(pane, conn, id, result),
                Said::Gone { pane, conn, why } => changed |= self.editor_gone(pane, conn, why),
            }
        }
        for h in hellos {
            let Some(h) = self.editor_hello(h) else { continue };
            if self.editors.held.len() < HELD {
                self.editors.held.push(h);
            } else {
                self.refuse(h.pid, "too many wait for their pane");
            }
        }
        let late: Vec<PaneId> = self.editors.channels.iter().filter(|(_, c)| c.sent.is_some_and(|(_, at)| at.elapsed() >= ANSWER)).map(|(id, _)| *id).collect();
        for id in late {
            if let Some(c) = self.editors.channels.get_mut(&id) {
                c.sent = None;
            }
            match self.editors.inflight.remove(&id) {
                Some(Flight::Status(_)) => {
                    self.editors.quiet.insert(id);
                    crate::log::warn_every("editor status late", Duration::from_secs(60), &format!("pane {id}: its editor did not say which files are modified within {} s", ANSWER.as_secs()));
                }
                _ => crate::log::warn(&format!("pane {id}: its editor did not answer an open within {} s", ANSWER.as_secs())),
            }
            self.editor_send(id);
        }
        let due: Vec<PaneId> = self.editors.channels.keys().filter(|id| self.editors.asked.get(id).is_none_or(|at| at.elapsed() >= STATUS)).copied().collect();
        for id in due {
            self.ask_status(id);
        }
        let late: Vec<PaneId> = self.editors.waiting.iter().filter(|(_, at)| at.elapsed() >= START).map(|(id, _)| *id).collect();
        for id in late {
            self.editors.waiting.remove(&id);
            changed |= self.not_connected(id);
        }
        changed
    }

    /// Gives the connection to the editor pane whose editor made it; hands it back to wait while a pane is still
    /// starting, and closes it otherwise.
    fn editor_hello(&mut self, h: Hello) -> Option<Hello> {
        if h.started.is_some_and(|s| s > h.accepted) {
            self.refuse(h.pid, "the process is gone");
            return None;
        }
        let mut starting = false;
        let mut found = None;
        for p in self.spaces.iter().flat_map(Space::all_panes) {
            let Some(kind) = editor_kind(&p.argv) else { continue };
            if self.editors.channels.contains_key(&p.id) {
                continue;
            }
            starting |= p.pty.starting();
            let Some(shell) = p.pty.shell_pid() else { continue };
            if crate::esock::is_editor(h.pid, shell as i32, kind == EditorKind::Nvim, crate::transport::parent_pid, crate::esock::exe, |pid| crate::pty::procargs(pid).map(|a| a.1)) {
                found = Some((p.id, kind));
                break;
            }
        }
        let Some((id, kind)) = found else {
            if starting && h.at.elapsed() < START {
                return Some(h);
            }
            self.refuse(h.pid, "not an editor nerd started, or one already connected");
            return None;
        };
        match Channel::open(h.stream, kind.wire(), 1, id, self.editors.tx.clone(), self.bell.clone()) {
            Ok(c) => {
                self.editors.channels.insert(id, c);
                self.editors.waiting.remove(&id);
                self.editors.lost.remove(&id);
                crate::log::info(&format!("pane {id}: its editor connected"));
                self.editor_send(id);
            }
            Err(e) => crate::log::error(&format!("pane {id}: its editor's connection failed: {e}")),
        }
        None
    }

    fn refuse(&mut self, pid: i32, why: &str) {
        #[cfg(test)]
        {
            self.editors.refused += 1;
        }
        crate::log::warn_limited("editor socket refused", &format!("refused an editor connection from pid {pid}: {why}"));
    }

    /// The answer to the request in flight; any other id, an abandoned one included, is passed over.
    fn editor_reply(&mut self, pane: PaneId, conn: u64, id: u32, result: Answer) -> bool {
        let Some(c) = self.editors.channels.get_mut(&pane).filter(|c| c.conn() == conn) else { return false };
        // Any answer, a late one too, says the editor reads again.
        self.editors.quiet.remove(&pane);
        if c.sent.map(|(sent, _)| sent) != Some(id) {
            return false;
        }
        c.sent = None;
        match (self.editors.inflight.remove(&pane), result) {
            (Some(Flight::Status(files)), Answer::Modified(flags)) if flags.len() == files.len() => {
                let modified = files.into_iter().zip(flags).filter(|(_, m)| *m).map(|(f, _)| f).collect();
                self.set_modified(pane, modified)
            }
            (Some(Flight::Status(_)), _) => {
                crate::log::warn_every("editor status wrong", Duration::from_secs(60), &format!("pane {pane}: its editor's answer about modified files was not one boolean for each file asked about"));
                false
            }
            (sent, result @ (Answer::Done | Answer::ReadOnly)) => {
                if let Some(Flight::Open(path)) = sent
                    && let Some(Place::Files(si)) = self.locate(pane)
                {
                    self.spaces[si].files.editors.opened.entry(pane).or_default().insert(path);
                }
                if result == Answer::ReadOnly {
                    crate::log::info("file opened read-only in the editor pane: it has a swap file");
                    self.notice = Some(READ_ONLY.into());
                } else {
                    crate::log::info("file opened in the editor pane");
                }
                self.after_open(pane);
                true
            }
            (_, _) => {
                crate::log::warn(&format!("pane {pane}: its editor could not open the file"));
                self.after_open(pane);
                false
            }
        }
    }

    /// An open was answered: the next file wanted goes first, else the question which files are modified.
    fn after_open(&mut self, pane: PaneId) {
        if self.editors.wanted.contains_key(&pane) {
            self.editor_send(pane);
        } else {
            self.ask_status(pane);
        }
    }

    /// The channel ended: its editor takes no file from now on; `✎` keeps what it last said it has unsaved.
    fn editor_gone(&mut self, pane: PaneId, conn: u64, why: Option<String>) -> bool {
        if !self.editors.channels.get(&pane).is_some_and(|c| c.conn() == conn) {
            return false;
        }
        self.editors.channels.remove(&pane);
        self.editors.inflight.remove(&pane);
        self.editors.lost.insert(pane, Lost::Ended);
        match why {
            None => crate::log::info(&format!("pane {pane}: its editor's channel ended")),
            Some(w) => crate::log::warn(&format!("pane {pane}: its editor's channel closed: {w}")),
        }
        false
    }

    /// The pane's editor did not connect within `START`: it takes no file until it does.
    fn not_connected(&mut self, id: PaneId) -> bool {
        crate::log::warn(&format!("pane {id}: its editor did not connect within {} s", START.as_secs()));
        self.editors.lost.insert(id, Lost::NotConnected);
        false
    }

    /// The channel the previous build handed over for pane `id`, `next` its next request id.
    pub(super) fn adopt_channel(&mut self, id: PaneId, fd: RawFd, next: u32) {
        let Some(kind) = self.pane(id).and_then(|p| editor_kind(&p.argv)) else {
            let _ = nix::unistd::close(fd);
            return;
        };
        match Channel::adopt(fd, kind.wire(), next, id, self.editors.tx.clone(), self.bell.clone()) {
            Ok(c) => {
                self.editors.channels.insert(id, c);
            }
            Err(e) => crate::log::error(&format!("pane {id}: its editor's channel did not carry over: {e}")),
        }
    }

    /// An editor pane nerd started that leaves with an error within `START` did not start: a notice says so.
    pub(super) fn editor_left(&mut self, id: PaneId, how: &str) {
        let Some(at) = self.editors.started.remove(&id) else { return };
        let Some(word) = self.pane(id).and_then(|p| marker(&p.argv).and_then(|m| p.argv.get(m + 1))).cloned() else { return };
        // The broker words it `code N` or `signal N (NAME)`; anything else does not say it failed.
        let how = match how.strip_prefix("code ") {
            Some("0") => return,
            Some(n) => format!("exit {n}"),
            None if how.starts_with("signal ") => how.to_string(),
            None => return,
        };
        if at.elapsed() < START {
            self.notice = Some(format!("the editor {word} did not start ({how})"));
        }
    }

    /// Ctrl+click on a link in a pane whose folder is `cwd`: a text file opens in the active space's block editor at its
    /// line, as the tree's explicit opens do, the block opened if it is closed; anything else opens in the system.
    pub(super) fn open_link(&mut self, link: crate::links::Link, cwd: &Path, from: &crate::policy::Isolation) {
        if let Some((path, line)) = link_file(&link, cwd) {
            let abs = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
            if let Some(no) = self.refused(&abs.to_string_lossy(), false) {
                self.notice = Some(no.into());
                return;
            }
            // A path a narrowed pane printed never reaches an editor with a wider kind of access than that pane's own.
            let takes = self.block_target(&abs).and_then(|id| self.pane(id)).map_or_else(|| self.block_isolation(self.active), |p| p.isolation.clone());
            if !self.nerd_editor() && !no_wider(&takes, from) {
                self.notice = Some(NARROWER.into());
                return;
            }
            if self.tree().is_none() {
                self.toggle_tree();
            }
            // A file the editor cannot take shows in the preview, as nerd's own editor shows every file: selected when the
            // tree holds it, else set aside, the tree untouched.
            let nerd = self.nerd_editor();
            let mut aside = None;
            if (nerd || self.block_target(&abs).is_some_and(|id| self.unreachable(id).is_some()))
                && let Some(t) = self.tree_mut()
            {
                // Under the root as written, through a linked folder too, it keeps that row, if it names the same file.
                let written = abs.components().fold(PathBuf::new(), |mut p, c| {
                    if c == std::path::Component::ParentDir { p.pop(); } else { p.push(c) }
                    p
                });
                let real = abs.canonicalize().unwrap_or_else(|_| written.clone());
                let same = written.canonicalize().is_ok_and(|w| w == real);
                match [&written, &real].into_iter().filter(|f| same || *f == &real).find(|f| f.starts_with(t.root())) {
                    Some(file) => t.reveal(file, line),
                    None => aside = Some(real.clone()),
                }
            }
            self.open_in_editor(path, line, false);
            if let Some(file) = aside
                && let Some(t) = self.tree_mut()
            {
                t.set_aside(Some(file), line);
                // The keys go with it, so none acts on the tree's selected row while the preview shows another file.
                if !nerd {
                    self.focus = Focus::Tree;
                }
            }
            return;
        }
        #[cfg(not(test))]
        let opened = crate::links::open(&link, cwd);
        #[cfg(test)]
        let opened = {
            self.editors.to_system.push(link);
            Ok::<(), String>(())
        };
        match opened {
            Ok(()) => self.toast = Some("opened".to_string()),
            Err(e) => self.notice = Some(e),
        }
    }

    /// For the next build: since when a hook call's file change is news to an editor.
    pub fn hooks_since(&self) -> u64 {
        self.editors.since
    }

    /// The block editor, in any space, that holds `file` (a canonical path), by its editor's word.
    fn editor_holding(&self, file: &Path) -> Option<String> {
        self.spaces.iter().map(|sp| &sp.files.editors).find_map(|e| {
            let holds = |p: &&Pane| e.files_of(p.id).iter().any(|q| q.canonicalize().is_ok_and(|q| q == file));
            e.panes.values().find(holds).map(|p| editor_word(&p.argv).unwrap_or("the editor").to_string())
        })
    }

    /// Agent pane `pane`'s hook says its calls changed `paths`: one a block editor holds gets the notice.
    pub(super) fn agent_wrote(&mut self, pane: PaneId, paths: Vec<String>) -> bool {
        let Some(p) = self.pane(pane) else { return false };
        let (cwd, agent) = (p.cwd.clone(), agent_title(p.agent.as_deref()));
        let mut told = false;
        for path in paths {
            let Ok(file) = crate::links::resolve_path(&path, &cwd).canonicalize() else { continue };
            if let Some(editor) = self.editor_holding(&file) {
                self.editors.hooked.retain(|_, at| at.elapsed() < HOOKED);
                self.editors.hooked.insert(file.clone(), Instant::now());
                self.notice = Some(changed_line(&file, &agent, &editor, true));
                crate::log::info("an agent changed a file open in the editor pane (its hook said)");
                told = true;
            }
        }
        told
    }

    /// A look of the probe at the files block editor `id` holds, each with its time of change and when it was looked at:
    /// a newer time while an agent whose hook names no files works in its space gives the notice once, at the next look,
    /// unless a key of the person reached the editor after the look before, or a hook named the file.
    // ceiling: buffers closed inside the editor are not seen, so their files are still watched; the way past is the editor telling nerd.
    pub(super) fn editor_mtimes(&mut self, id: PaneId, mtimes: Vec<Looked>) -> bool {
        let Some(Place::Files(si)) = self.locate(id) else { return false };
        let Some(p) = self.pane(id) else { return false };
        let (typed, editor) = (p.pty.typed, editor_word(&p.argv).unwrap_or("the editor").to_string());
        let working = |p: &&Pane| p.term.shown() == AgentState::Working && p.agent.as_deref().is_some_and(|a| !NAMING.contains(&a));
        let agent = self.spaces[si].tab_panes().find(working).map(|p| agent_title(p.agent.as_deref()));
        let Editors { mtimes: all, hooked, .. } = &mut self.editors;
        let seen = all.entry(id).or_default();
        seen.retain(|f, _| mtimes.iter().any(|(m, ..)| m == f));
        let mut said = None;
        // One file the editor holds under two spellings comes back twice, under its one whole path.
        let mut done = std::collections::HashSet::new();
        for (file, m, looked) in mtimes {
            if !done.insert(file.clone()) {
                continue;
            }
            let Some(m) = m else {
                seen.remove(&file);
                continue;
            };
            let Some(before) = seen.insert(file.clone(), Seen { changed: m, looked, due: None }) else { continue };
            if hooked.get(&file).is_some_and(|at| at.elapsed() < HOOKED) {
                continue;
            }
            if let Some(agent) = before.due {
                said = Some(changed_line(&file, &agent, &editor, false));
            }
            // A key after the look before, or just before it, came with the change: the person's own save.
            if m > before.changed && typed.is_none_or(|t| t + SAVE <= before.looked) && let Some(s) = seen.get_mut(&file) {
                s.due = agent.clone();
            }
        }
        let Some(n) = said else { return false };
        crate::log::info("an agent changed a file open in the editor pane (its time of change said)");
        self.notice = Some(n);
        true
    }
}

/// What the app's tests outside this module reach of its editors.
#[cfg(test)]
impl App {
    /// Block editor `id` connected as vim connects: the test is the editor at the other end, which reads with a short timeout.
    pub(super) fn fake_vim(&mut self, id: PaneId) -> std::os::unix::net::UnixStream {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let c = Channel::open(ours, Wire::Json, 1, id, self.editors.tx.clone(), self.bell.clone()).unwrap();
        self.editors.channels.insert(id, c);
        self.editors.on = true;
        theirs.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        theirs
    }

    /// The editor socket listens, as the server's does.
    pub(super) fn editors_listen(&mut self) {
        self.editors.on = true;
    }

    /// The files plugins were told the person chose.
    pub(super) fn chosen(&self) -> &[PathBuf] {
        &self.editors.chosen
    }

    /// The links Ctrl+click handed to the system.
    pub(super) fn to_system(&self) -> &[crate::links::Link] {
        &self.editors.to_system
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::SystemTime;

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    fn ago(d: Duration) -> Instant {
        Instant::now().checked_sub(d).unwrap()
    }

    fn log() -> String {
        std::fs::read_to_string(crate::session::state_dir().join("daemon.log")).unwrap_or_default()
    }

    #[test]
    fn the_argv_runs_the_editor_through_the_login_shell_with_the_path_as_an_argument() {
        assert_eq!(editor_argv("/bin/zsh", "nvim", Some(3), "/a b/c", false), words(&["/bin/zsh", "-l", "-i", "-c", "exec \"$@\"", "nerd-editor", "nvim", "+3", "/a b/c"]));
        for sh in ["/bin/bash", "/bin/sh", "/bin/ksh", "/bin/dash", "/opt/homebrew/bin/bash"] {
            assert_eq!(editor_argv(sh, "vim", None, "/x", false)[..6], words(&[sh, "-l", "-i", "-c", "exec \"$@\"", "nerd-editor"]), "{sh}");
        }
        assert_eq!(editor_argv("/opt/homebrew/bin/fish", "vi", Some(7), "/x", false), words(&["/opt/homebrew/bin/fish", "-l", "-i", "-c", "exec $argv[2..-1]", "nerd-editor", "vi", "+7", "/x"]));
        assert_eq!(editor_argv("/usr/local/bin/nu", "nvim -u NONE", None, "/x", false), words(&["/bin/sh", "-c", "exec \"$@\"", "nerd-editor", "nvim", "-u", "NONE", "/x"]), "any other shell: /bin/sh");
    }

    #[test]
    fn with_the_channel_on_the_editor_is_told_to_connect_right_after_its_name() {
        let nvim = editor_argv("/bin/zsh", "nvim -u NONE", Some(2), "/x", true);
        assert_eq!(nvim[6..], words(&["nvim", "--cmd", crate::esock::NVIM_BOOT, "-u", "NONE", "+2", "/x"]));
        for vim in ["vim", "/usr/bin/vi"] {
            assert_eq!(editor_argv("/bin/zsh", vim, None, "/x", true)[6..], words(&[vim, "--cmd", crate::esock::VIM_FN, "--cmd", crate::esock::VIM_BOOT, "/x"]), "{vim}");
        }
        assert!(!editor_argv("/bin/zsh", "vim", None, "/x", false).iter().any(|w| w == "--cmd"), "off: no bootstrap");
        assert_eq!(editor_argv("/bin/zsh", "nano", None, "/x", true)[6..], words(&["nano", "/x"]), "nothing for an editor nerd does not support");
    }

    #[test]
    fn the_kind_comes_back_from_the_argv_and_only_from_the_markers_place() {
        let cases = [("vi", Some(EditorKind::Vim)), ("vim", Some(EditorKind::Vim)), ("/usr/bin/vim", Some(EditorKind::Vim)), ("nvim -u NONE", Some(EditorKind::Nvim)), ("/opt/homebrew/bin/nvim", Some(EditorKind::Nvim)), ("hx", None), ("helix", None), ("nano", None), ("code -w", None), ("nerd-editor", None)];
        for shell in ["/bin/zsh", "/opt/homebrew/bin/fish", "/usr/local/bin/nu"] {
            for channel in [false, true] {
                for (setting, kind) in cases {
                    let argv = editor_argv(shell, setting, Some(1), "/p", channel);
                    assert_eq!(editor_kind(&argv), kind, "{shell} {setting}");
                    assert!(started_editor(&argv), "{shell} {setting}: closes with its editor");
                }
            }
        }
        assert_eq!(editor_kind(&shell_argv()), None, "a shell pane");
        assert!(!started_editor(&shell_argv()));
        assert_eq!(editor_kind(&words(&["vim", "nerd-editor", "x"])), None);
        assert_eq!(editor_kind(&words(&["/bin/zsh", "-l", "-i", "-c", "vim", "nerd-editor", "vim"])), None, "another script before the marker");
        assert_eq!(editor_kind(&words(&["/bin/zsh", "-l", "-i", "-c", "exec \"$@\"", "x", "nerd-editor", "vim"])), None, "the marker elsewhere");
        assert_eq!(editor_kind(&[]), None);
    }

    #[test]
    fn an_editor_nerd_does_not_support_gives_way_to_nvim_else_vim_and_says_so() {
        let both = |n: &str| Some(PathBuf::from(format!("/opt/homebrew/bin/{n}")));
        let vim_only = |n: &str| (n == "vim").then(|| PathBuf::from("/usr/bin/vim"));
        assert_eq!(editor_setting("", both), ("vi".into(), None), "nothing set: vi");
        assert_eq!(editor_setting("nvim -u NONE", both), ("nvim -u NONE".into(), None), "with its arguments");
        assert_eq!(editor_setting("/usr/bin/vim", both), ("/usr/bin/vim".into(), None));
        assert_eq!(editor_setting("hx", both), ("/opt/homebrew/bin/nvim".into(), Some("the editor hx is not supported; using nvim".into())));
        assert_eq!(editor_setting("code -w", vim_only), ("/usr/bin/vim".into(), Some("the editor code is not supported; using vim".into())));
        assert_eq!(editor_setting("nano", |_| None).0, "vim");
    }

    /// Pane 1 a shell in the tab, focused, and pane 2 an editor of `setting` in the space's file block, just started and
    /// waiting for its connection, on terminals that go nowhere; the editor socket is on.
    fn with_app(tag: &str, setting: &str, f: impl FnOnce(&mut App)) {
        crate::session::tests::with_temp_state_dir(&format!("editor-{tag}"), || {
            let null = || std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
            let mut app = App::new(Config { editor: "vim".into(), ..Config::default() });
            let (shell, _shell_out) = Pty::fake(1, null());
            let (editor, _editor_out) = Pty::fake(2, null());
            let dir = PathBuf::from("/private/tmp");
            let one = Pane::new(1, Term::new(80, 24, 100), shell, dir.clone(), shell_argv());
            let two = Pane::new(2, Term::new(80, 24, 100), editor, dir.clone(), editor_argv(&user_shell(), setting, None, "/x", true));
            let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, one)]), isolation_new: None };
            app.spaces.push(Space { name: None, cwd: dir, tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
            app.spaces[0].files.editors.add(two);
            app.next_id = 3;
            app.editors.on = true;
            app.editors.waiting.insert(2, Instant::now());
            f(&mut app);
        });
    }

    /// The JSON request a fake vim is sent for `path`.
    fn call(path: &str, line: u32, id: i64) -> serde_json::Value {
        serde_json::json!(["call", "NerdOpen", [path, line, 0], -id])
    }

    /// The JSON question a fake vim is asked about `paths`.
    fn status(paths: &[&str], id: i64) -> serde_json::Value {
        serde_json::json!(["call", "NerdModified", [paths], -id])
    }

    /// The notice of a new editor pane tried for `path`: no broker in a unit test.
    fn tried(app: &App, setting: &str, path: &Path, channel: bool) -> bool {
        let argv = editor_argv(&user_shell(), setting, None, &path.to_string_lossy(), channel).join(" ");
        app.notice.as_deref().is_some_and(|n| n.starts_with(&format!("failed to launch {argv}: ")))
    }

    /// Pane 2's channel on one end of a socket pair; the test is the editor at the other.
    fn fake_channel(app: &mut App, wire: Wire) -> UnixStream {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let c = Channel::open(ours, wire, 1, 2, app.editors.tx.clone(), app.bell.clone()).unwrap();
        app.editors.channels.insert(2, c);
        app.editors.waiting.remove(&2);
        theirs.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        theirs
    }

    /// The JSON requests the fake editor has been sent so far.
    fn requests(peer: &mut UnixStream) -> Vec<serde_json::Value> {
        let mut bytes = Vec::new();
        let mut b = [0u8; 4096];
        while let Ok(n @ 1..) = peer.read(&mut b) {
            bytes.extend_from_slice(&b[..n]);
        }
        serde_json::Deserializer::from_slice(&bytes).into_iter::<serde_json::Value>().map(Result::unwrap).collect()
    }

    fn tick_for(app: &mut App, d: Duration) {
        let until = Instant::now() + d;
        while Instant::now() < until {
            app.tick_editor();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn one_request_is_in_flight_and_only_the_latest_file_waits_behind_it() {
        with_app("flight", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            for i in 0..50 {
                app.open_in_editor(PathBuf::from(format!("/d/{i}.txt")), None, false);
            }
            assert_eq!((app.focus, app.key_pane()), (Focus::Content, Some(2)), "the block's editor has the keys");
            assert_eq!(requests(&mut peer), [call("/d/0.txt", 0, 1)], "the first alone");
            peer.write_all(br#"[-1,"done"]"#).unwrap();
            tick_for(app, Duration::from_millis(100));
            assert_eq!(requests(&mut peer), [call("/d/49.txt", 0, 2)], "then the latest, and nothing between");
            assert!(log().contains("file opened in the editor pane"), "{}", log());
            assert!(!log().contains("/d/"), "no path in the log");
        });
    }

    #[test]
    fn an_unanswered_request_is_given_up_after_two_seconds_and_its_late_answer_passed_over() {
        with_app("abandon", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            app.open_in_editor(PathBuf::from("/d/b.txt"), Some(3), false);
            assert_eq!(requests(&mut peer).len(), 1);
            app.editors.channels.get_mut(&2).unwrap().sent.as_mut().unwrap().1 = ago(ANSWER);
            app.tick_editor();
            assert_eq!(requests(&mut peer), [call("/d/b.txt", 3, 2)], "the next one goes");
            assert!(log().contains("pane 2: its editor did not answer an open within 2 s"), "{}", log());
            peer.write_all(br#"[-1,"readonly"][-9,"readonly"]"#).unwrap();
            tick_for(app, Duration::from_millis(100));
            assert_eq!(app.notice, None, "a late answer and one to an id never sent are passed over");
            assert!(app.editors.channels[&2].sent.is_some_and(|(id, _)| id == 2));
            peer.write_all(br#"[-2,"readonly"]"#).unwrap();
            tick_for(app, Duration::from_millis(100));
            assert_eq!(app.notice.as_deref(), Some("opened read-only: it has a swap file (another vim, or one that crashed)"));
        });
    }

    /// The content part and the line on top of the preview, as the active space's block has them.
    fn shows(app: &App) -> (bool, Option<String>) {
        let f = app.files().unwrap();
        (f.over, f.unreachable.clone())
    }

    #[test]
    fn a_message_past_the_limits_closes_the_channel_and_the_next_file_shows_in_the_preview_with_why() {
        with_app("broken", "nvim", |app| {
            let mut peer = fake_channel(app, Wire::Msgpack);
            peer.write_all(&[0x91; 64]).unwrap();
            tick_for(app, Duration::from_millis(200));
            assert!(!app.editors.channels.contains_key(&2), "closed");
            assert_eq!(app.notice, None, "no notice: the preview says it");
            assert!(log().contains("pane 2: its editor's channel closed: a message nested over 8 deep"), "{}", log());
            let mut b = [0u8; 1];
            assert!(matches!(peer.read(&mut b), Ok(0)), "the other end sees it closed");
            let next = app.next_id;
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            let ended = "Editing is off: the connection to nvim ended. Close this editor and open the file again.";
            assert_eq!(shows(app), (true, Some(ended.to_string())), "the preview, with why on top");
            assert_eq!((app.next_id, app.editors.wanted.len()), (next, 0), "no pane opens on its own, and nothing waits");
            app.open_in_editor(PathBuf::from("/d/b.txt"), None, false);
            assert_eq!(shows(app), (true, Some(ended.to_string())), "every time");
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, true);
            assert!(tried(app, "vim", Path::new("/d/a.txt"), true), "Open in new editor pane still opens one: {:?}", app.notice);
        });
    }

    #[test]
    fn an_answer_or_an_end_from_a_connection_that_was_replaced_is_passed_over() {
        with_app("stale", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert_eq!(requests(&mut peer).len(), 1);
            let conn = app.editors.channels[&2].conn();
            app.editors.tx.send(Said::Reply { pane: 2, conn: conn + 1000, id: 1, result: Answer::ReadOnly }).unwrap();
            app.editors.tx.send(Said::Gone { pane: 2, conn: conn + 1000, why: Some("x".into()) }).unwrap();
            app.tick_editor();
            assert_eq!(app.notice, None);
            assert!(app.editors.channels.get(&2).is_some_and(|c| c.sent.is_some()), "still connected, the request still in flight");
            app.editors.tx.send(Said::Reply { pane: 2, conn, id: 1, result: Answer::ReadOnly }).unwrap();
            app.tick_editor();
            assert_eq!(app.notice.as_deref(), Some(READ_ONLY), "the same answer on its own connection");
        });
    }

    #[test]
    fn a_peer_started_after_its_connection_was_accepted_is_refused() {
        with_app("reused", "vim", |app| {
            let me = std::process::id() as i32;
            app.pane_mut(2).unwrap().pty.child_pid = Some(me as u32);
            let accepted = crate::msock::wall_micros();
            let (ours, _theirs) = UnixStream::pair().unwrap();
            let h = Hello { stream: ours, pid: me, started: Some(accepted + 1), accepted, at: Instant::now(), _slot: Default::default() };
            app.editors.tx.send(Said::Hello(h)).unwrap();
            app.tick_editor();
            assert_eq!((app.editors.refused, app.editors.channels.len()), (1, 0), "its pid was another process's at the accept");
            let (ours, _theirs) = UnixStream::pair().unwrap();
            let h = Hello { stream: ours, pid: me, started: Some(accepted), accepted, at: Instant::now(), _slot: Default::default() };
            app.editors.tx.send(Said::Hello(h)).unwrap();
            app.tick_editor();
            assert!(app.editors.channels.contains_key(&2), "started before: taken");
        });
    }

    #[test]
    fn an_editor_that_did_not_connect_within_two_seconds_leaves_files_in_the_preview_and_gets_its_own_when_it_does() {
        with_app("waiting", "vim -u NONE", |app| {
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert_eq!(app.editors.wanted.get(&2).map(|w| w.path.as_str()), Some("/d/a.txt"), "it waits for the editor");
            assert_eq!(shows(app), (false, None), "still starting: its file waits, the editor shows");
            app.tick_editor();
            app.editors.waiting.insert(2, ago(START));
            app.tick_editor();
            assert_eq!(app.notice, None, "no notice: the preview says it");
            assert!(log().contains("pane 2: its editor did not connect within 2 s"), "{}", log());
            app.open_in_editor(PathBuf::from("/d/b.txt"), None, false);
            assert_eq!(shows(app), (true, Some("vim did not connect to nerd: close this editor and open the file again.".into())));
            let mut peer = fake_channel(app, Wire::Json);
            app.editors.lost.remove(&2);
            app.editor_send(2);
            assert_eq!(requests(&mut peer), [call("/d/a.txt", 0, 1)], "the file waited for it");
        });
    }

    #[test]
    fn a_block_editor_wider_than_the_active_tab_takes_no_file_and_one_no_wider_does() {
        use crate::policy::{Files, Isolation, Network};
        let iso = |files: Files, network: Network| Isolation { files, network };
        let wider = [
            (iso(Files::Everything, Network::Open), iso(Files::Folder, Network::Open)),
            (iso(Files::Everything, Network::Open), iso(Files::Everything, Network::None)),
            (iso(Files::Folder, Network::Providers(vec!["pi".into()])), iso(Files::Folder, Network::Providers(vec!["pi/deepseek".into()]))),
        ];
        for (editor, tab) in wider {
            with_app("wider", "vim", |app| {
                let mut peer = fake_channel(app, Wire::Json);
                app.pane_mut(2).unwrap().isolation = editor.clone();
                app.spaces[0].tabs[0].isolation_new = Some(tab.clone());
                app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
                assert_eq!(shows(app), (true, Some(WIDER.to_string())), "{editor:?} under {tab:?}: an explicit open shows the preview, with why on top");
                app.open_in_editor(PathBuf::from("/d/b.txt"), None, false);
                assert_eq!(shows(app), (true, Some(WIDER.to_string())), "every time");
                assert_eq!((requests(&mut peer), app.next_id, app.editors.wanted.len()), (Vec::new(), 3, 0), "nothing sent, no pane opens on its own");
            });
        }
        with_app("account", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            app.spaces[0].tabs[0].isolation_new = Some(iso(Files::Account("scout".into()), Network::Open));
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert_eq!(shows(app), (true, Some(ACCOUNT.to_string())), "a tab set to another account says so");
            assert!(requests(&mut peer).is_empty(), "nothing sent");
        });
        let fits = [
            (iso(Files::Folder, Network::None), iso(Files::Folder, Network::None)),
            (iso(Files::Folder, Network::None), iso(Files::Everything, Network::Open)),
            (iso(Files::Folder, Network::Providers(vec!["pi".into()])), iso(Files::Everything, Network::Providers(vec!["claude".into(), "pi".into()]))),
        ];
        for (editor, tab) in fits {
            with_app("fits", "vim", |app| {
                let mut peer = fake_channel(app, Wire::Json);
                app.pane_mut(2).unwrap().isolation = editor.clone();
                app.spaces[0].isolation_new = Some(tab.clone());
                app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
                assert_eq!((shows(app), requests(&mut peer)), ((false, None), vec![call("/d/a.txt", 0, 1)]), "{editor:?} under {tab:?}");
            });
        }
    }

    #[test]
    fn a_file_goes_to_a_block_editor_no_wider_than_the_tab_before_the_focused_or_the_holding_one() {
        with_app("wider-pick", "vim", |app| {
            let null = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
            let (pty, _out) = Pty::fake(3, null);
            app.spaces[0].files.editors.add(Pane::new(3, Term::new(80, 24, 100), pty, "/private/tmp".into(), editor_argv(&user_shell(), "vim", None, "/y", true)));
            app.spaces[0].files.editors.shown.insert(3, PathBuf::from("/d/a.txt"));
            app.pane_mut(2).unwrap().isolation.files = crate::policy::Files::Folder;
            assert_eq!(app.block_target(Path::new("/d/a.txt")), Some(3), "all open: the one that holds it");
            app.spaces[0].isolation_new = Some(crate::policy::Isolation { files: crate::policy::Files::Folder, ..Default::default() });
            assert_eq!(app.block_target(Path::new("/d/a.txt")), Some(2), "neither the holding nor the focused one is too wide");
            app.pane_mut(2).unwrap().isolation = Default::default();
            assert_eq!(app.block_target(Path::new("/d/a.txt")), Some(3), "none fits: the focused one, which says why");
            assert_eq!(app.unreachable(3).as_deref(), Some(WIDER));
        });
    }

    #[test]
    fn an_editor_is_sent_to_the_socket_only_while_the_path_names_the_one_nerd_bound() {
        let dir = short_dir();
        let sock = dir.join("e.sock");
        let node = crate::esock::bind(&sock).unwrap().node.unwrap();
        assert!(same_node(&node));
        let _theirs = std::os::unix::net::UnixListener::bind(dir.join("x.sock")).unwrap();
        std::fs::remove_file(&sock).unwrap();
        std::os::unix::fs::symlink(dir.join("x.sock"), &sock).unwrap();
        assert!(!same_node(&node), "a link put in its place");
        std::fs::remove_file(&sock).unwrap();
        assert!(!same_node(&node), "gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_the_socket_off_an_open_shows_why_in_the_preview_and_only_an_explicit_open_starts_an_editor() {
        let long = PathBuf::from(format!("/private/tmp/{}.esock", "n".repeat(100)));
        let e = crate::esock::bind(&long).unwrap_err();
        assert_eq!(off_line(long.as_os_str().len(), &e.to_string()), "Editing is off: nerd's editor socket path is 119 bytes, macOS allows 103. Use a shorter NERD_STATE_DIR, then restart nerd.");
        assert_eq!(off_line(40, "Permission denied (os error 13)"), "Editing is off: nerd could not create its editor socket (Permission denied (os error 13)). Restart nerd; the log has details.");
        with_app("off", "vim", |app| {
            app.editors.on = false;
            app.editors_off(&long, &e);
            let why = off_line(long.as_os_str().len(), &e.to_string());
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert_eq!(shows(app), (true, Some(why.clone())), "the block's editor cannot take it");
            assert!(app.editors.wanted.is_empty(), "nothing waits for an editor that cannot connect");
            app.spaces[0].files.editors.remove(2);
            let next = app.next_id;
            app.selection_moved();
            assert_eq!((app.next_id, shows(app)), (next, (true, None)), "a selection only shows the file");
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert!(tried(app, "vim", Path::new("/d/a.txt"), false), "an explicit open starts one: {:?}", app.notice);
            assert!(!app.notice.as_deref().unwrap_or_default().contains("--cmd"), "no bootstrap");
        });
    }

    #[test]
    fn an_unsupported_setting_starts_nvim_or_vim_instead_and_says_so_once() {
        with_app("fallback", "vim", |app| {
            app.cfg.editor = "hx".into();
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, true);
            let (setting, _) = editor_setting("hx", found);
            assert!(kind_of(Some(&setting)).is_some(), "{setting}");
            assert!(tried(app, &setting, Path::new("/d/a.txt"), true), "{:?}", app.notice);
            let notice = format!("the editor hx is not supported; using {}", base(&setting));
            app.tell_unsupported(Some(notice.clone()));
            assert_eq!(app.notice.as_deref(), Some(notice.as_str()));
            app.notice = None;
            app.tell_unsupported(Some(notice));
            assert_eq!(app.notice, None, "once per server");
        });
    }

    #[test]
    fn a_connection_before_its_panes_pid_is_known_waits_two_seconds_at_most() {
        with_app("held", "vim", |app| {
            app.pane_mut(2).unwrap().pty = Pty::waiting(2, 80, 24, crate::bell::new().0);
            let me = std::process::id() as i32;
            let hello = |at: Instant| {
                let (ours, theirs) = UnixStream::pair().unwrap();
                (Hello { stream: ours, pid: me, started: None, accepted: crate::msock::wall_micros(), at, _slot: Default::default() }, theirs)
            };
            let (h, _late) = hello(ago(START));
            app.editors.tx.send(Said::Hello(h)).unwrap();
            let (h, _early) = hello(Instant::now());
            app.editors.tx.send(Said::Hello(h)).unwrap();
            app.tick_editor();
            assert_eq!((app.editors.held.len(), app.editors.refused), (1, 1), "the one past two seconds is closed");
            let null = std::fs::File::open("/dev/null").unwrap();
            assert!(!app.pane_mut(2).unwrap().pty.attach(null.into(), Some(me as u32)).unwrap());
            app.tick_editor();
            assert!(app.editors.channels.contains_key(&2) && app.editors.held.is_empty(), "taken once the pid is known");
            assert!(log().contains("pane 2: its editor connected"), "{}", log());
        });
    }

    #[test]
    fn a_new_editor_goes_into_the_block_with_the_tabs_isolation_and_in_a_tab_set_to_another_account_nothing_starts() {
        with_app("new", "vim", |app| {
            app.run_action(Action::TreeEditNew, &MenuCtx::Tree(PathBuf::from("/d/a.txt")));
            assert!(tried(app, "vim", Path::new("/d/a.txt"), true), "{:?}", app.notice);
            app.open_in_editor(PathBuf::from("/d/a\x15b"), None, false);
            assert_eq!(app.notice.as_deref(), Some(CONTROL_NAME));
            assert!(app.editors.wanted.is_empty());

            let folder = crate::policy::Isolation { files: crate::policy::Files::Folder, network: crate::policy::Network::None };
            let account = crate::policy::Isolation { files: crate::policy::Files::Account("someone".into()), network: crate::policy::Network::None };
            app.pane_mut(1).unwrap().isolation = account.clone();
            app.spaces[0].isolation_new = Some(folder.clone());
            assert_eq!(app.block_isolation(0), folder, "the space's, not the focused pane's");
            app.spaces[0].tabs[0].isolation_new = Some(account);
            let next = app.next_id;
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, true);
            assert_eq!(app.notice.as_deref(), Some("Open in editor: not in a tab set to another account"));
            assert_eq!(app.next_id, next, "no pane tried");
        });
    }

    #[test]
    fn a_tab_editor_pane_closes_with_its_editor_and_gets_no_shell_back() {
        with_app("reshell", "hx", |app| {
            let null = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
            let (pty, _out) = Pty::fake(3, null);
            let pane = Pane::new(3, Term::new(80, 24, 100), pty, PathBuf::from("/private/tmp"), editor_argv("/usr/local/bin/nu", "hx", None, "/x", false));
            let t = app.tab_mut().unwrap();
            t.layout.split(Dir::Horizontal, 3);
            t.panes.insert(3, pane);
            app.drop_pane(3, Some("exit 0"));
            assert!(!log().contains("pane 3: the shell would not start"), "{}", log());
            assert!(log().contains("pane 3 closed: its process left (exit 0)"), "{}", log());
            assert_eq!(app.tab().unwrap().panes.len(), 1);
            app.tab_mut().unwrap().panes.get_mut(&1).unwrap().argv = vec!["claude".into()];
            app.drop_pane(1, Some("exit 0"));
            assert!(log().contains("pane 1: the shell would not start"), "{}", log());
        });
    }

    #[test]
    fn the_tree_menu_offers_a_new_editor_pane_only_while_the_block_holds_an_editor() {
        let labels = |app: &App, path: &Path| match app.tree_menu(path.to_path_buf(), false, (1, 1)) {
            Overlay::Menu(m, _) => m.items.iter().take(3).map(|i| i.label.clone()).collect::<Vec<_>>(),
            _ => panic!("a menu"),
        };
        with_app("menu", "nvim", |app| {
            let file = PathBuf::from("/private/tmp/a.txt");
            assert_eq!(labels(app, &file), ["Open in editor", "Open in new editor pane", "Open in its app"]);
            app.screen = Rect::new(0, 0, 120, 40);
            app.overlay = app.tree_menu(file.clone(), false, (1, 1));
            let Overlay::Menu(m, _) = &app.overlay else { panic!("a menu") };
            let r = m.rect(app.screen);
            assert!(m.items[1].key.is_empty(), "no key of its own");
            assert_eq!(app.pointer_at(app.screen, r.x + 2, r.y + 2), crate::pointer::POINTER, "the item shows the hand");
            app.overlay = Overlay::None;
            app.spaces[0].files.editors.remove(2);
            assert_eq!(labels(app, &file), ["Open in editor", "Open in its app", "Insert path into pane"]);
        });
    }

    #[test]
    fn the_lines_on_top_of_the_preview_name_the_cause_and_the_fix() {
        let off = off_line(120, "x");
        assert_eq!(unreachable_line(Some(&off), false, false, None, "nvim").as_deref(), Some(off.as_str()), "the socket off");
        assert_eq!(unreachable_line(Some(&off), true, false, None, "nvim"), None, "a channel carried over an Update still reaches it");
        assert_eq!(unreachable_line(None, true, false, Some(Lost::Ended), "nvim"), None, "connected again");
        assert_eq!(unreachable_line(None, false, true, None, "nvim"), None, "still starting: the file waits for it");
        assert_eq!(unreachable_line(None, false, false, Some(Lost::Ended), "vim").as_deref(), Some("Editing is off: the connection to vim ended. Close this editor and open the file again."));
        let never = Some("nvim did not connect to nerd: close this editor and open the file again.");
        assert_eq!(unreachable_line(None, false, false, Some(Lost::NotConnected), "nvim").as_deref(), never);
        assert_eq!(unreachable_line(None, false, false, None, "nvim").as_deref(), never, "carried over an Update, never connected");
        assert_eq!(editor_word(&editor_argv("/bin/zsh", "/opt/homebrew/bin/nvim -u NONE", None, "/x", true)), Some("nvim"));
    }

    #[test]
    fn a_file_goes_to_the_editor_that_holds_it_else_the_focused_one() {
        with_app("target", "vim", |app| {
            let null = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
            let (pty, _out) = Pty::fake(3, null);
            app.spaces[0].files.editors.add(Pane::new(3, Term::new(80, 24, 100), pty, PathBuf::from("/private/tmp"), editor_argv(&user_shell(), "vim", None, "/y", true)));
            let e = &mut app.spaces[0].files.editors;
            e.opened.entry(2).or_default().insert(PathBuf::from("/d/held.txt"));
            assert_eq!(e.layout.as_ref().map(Layout::focused), Some(3), "the new one under it took the focus");
            assert_eq!(app.block_target(Path::new("/d/held.txt")), Some(2));
            assert_eq!(app.block_target(Path::new("/y")), Some(3), "what it started with");
            assert_eq!(app.block_target(Path::new("/d/new.txt")), Some(3));
            app.spaces[0].files.editors.layout = None;
            assert_eq!(app.block_target(Path::new("/d/held.txt")), None, "no editor in the block");
        });
    }

    /// The files block editor 2 has unsaved changes in, as nerd last heard: what `✎` marks.
    fn pencils(app: &App) -> Vec<String> {
        app.spaces[0].files.editors.modified.get(&2).into_iter().flatten().map(|p| p.to_string_lossy().into_owned()).collect()
    }

    /// The fake editor answers `answer` and nerd reads it.
    fn answer(app: &mut App, peer: &mut UnixStream, answer: &str) {
        peer.write_all(answer.as_bytes()).unwrap();
        tick_for(app, Duration::from_millis(50));
    }

    #[test]
    fn the_editor_is_asked_which_files_are_modified_after_each_open_and_once_a_second_and_the_pencil_follows_its_answer() {
        with_app("status", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            tick_for(app, Duration::from_millis(50));
            assert_eq!(requests(&mut peer), Vec::<serde_json::Value>::new(), "an editor that holds no file nerd sent is asked nothing");
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert_eq!(requests(&mut peer), [call("/d/a.txt", 0, 1)]);
            answer(app, &mut peer, r#"[-1,"done"]"#);
            assert_eq!(requests(&mut peer), [status(&["/d/a.txt"], 2)], "asked right after the open's answer");
            assert!(pencils(app).is_empty(), "an open alone is no change");
            answer(app, &mut peer, "[-2,[true]]");
            assert_eq!(pencils(app), ["/d/a.txt"], "the editor says it has unsaved changes");
            tick_for(app, Duration::from_millis(300));
            assert_eq!(requests(&mut peer), Vec::<serde_json::Value>::new(), "not again within a second");
            app.editors.asked.insert(2, ago(STATUS));
            app.tick_editor();
            assert_eq!(requests(&mut peer), [status(&["/d/a.txt"], 3)], "about once a second");
            answer(app, &mut peer, "[-3,[false]]");
            assert!(pencils(app).is_empty(), "saved: the mark goes");
            assert!(log().contains("file opened in the editor pane") && !log().contains("/d/"), "no path in the log: {}", log());
        });
    }

    #[test]
    fn an_open_never_waits_behind_the_question_about_modified_files_whose_late_answer_is_passed_over() {
        with_app("status-order", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            answer(app, &mut peer, r#"[-1,"done"]"#);
            assert_eq!(requests(&mut peer), [call("/d/a.txt", 0, 1), status(&["/d/a.txt"], 2)]);
            app.open_in_editor(PathBuf::from("/d/b.txt"), Some(4), false);
            assert_eq!(requests(&mut peer), [call("/d/b.txt", 4, 3)], "the open goes at once, the question unanswered");
            answer(app, &mut peer, "[-2,[true]]");
            assert!(pencils(app).is_empty(), "the answer to the question given up is passed over");
            assert!(app.editors.channels[&2].sent.is_some_and(|(id, _)| id == 3), "the open is still in flight");
            app.open_in_editor(PathBuf::from("/d/c.txt"), None, false);
            assert_eq!(requests(&mut peer), Vec::<serde_json::Value>::new(), "an open waits behind an open");
            answer(app, &mut peer, r#"[-3,"done"]"#);
            assert_eq!(requests(&mut peer), [call("/d/c.txt", 0, 4)], "the next open before any question");
            answer(app, &mut peer, r#"[-4,"done"]"#);
            assert_eq!(requests(&mut peer), [status(&["/d/c.txt", "/d/a.txt", "/d/b.txt"], 5)], "then the question, about every file sent: the one sent last first, then by path");
            app.editors.channels.get_mut(&2).unwrap().sent.as_mut().unwrap().1 = ago(ANSWER);
            app.tick_editor();
            assert!(app.editors.channels[&2].sent.is_none(), "a question unanswered for 2 s is given up");
            // Its log line is written once a minute at most, for the whole server: another test may have taken it.
            assert!(app.editors.quiet.contains(&2), "asked no more until it answers");
            answer(app, &mut peer, "[-5,[true,true,true]]");
            assert!(pencils(app).is_empty(), "and its late answer passed over");
        });
    }

    #[test]
    fn an_answer_about_modified_files_that_is_not_a_list_of_booleans_of_its_length_changes_no_pencil() {
        with_app("status-bad", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            answer(app, &mut peer, r#"[-1,"done"]"#);
            assert_eq!(requests(&mut peer), [call("/d/a.txt", 0, 1), status(&["/d/a.txt"], 2)]);
            answer(app, &mut peer, "[-2,[true]]");
            assert_eq!(pencils(app), ["/d/a.txt"]);
            let mut id = 3;
            for bad in ["[true,false]", "[false,true]", "[]", "[1]", r#"["true"]"#, "[null]", "[[true]]", "true", r#""done""#, r#"{"a":true}"#, r#""ERROR""#] {
                app.editors.asked.insert(2, ago(STATUS));
                app.tick_editor();
                assert_eq!(requests(&mut peer), [status(&["/d/a.txt"], id)], "{bad}");
                answer(app, &mut peer, &format!("[-{id},{bad}]"));
                assert_eq!(pencils(app), ["/d/a.txt"], "{bad}: no change");
                assert!(app.editors.channels.get(&2).is_some_and(|c| c.sent.is_none()), "{bad}: the channel stays, nothing in flight");
                id += 1;
            }
            assert!(log().contains("pane 2: its editor's answer about modified files was not one boolean for each file asked about"), "{}", log());
            app.open_in_editor(PathBuf::from("/d/b.txt"), None, false);
            assert_eq!(requests(&mut peer), [call("/d/b.txt", 0, id)]);
            answer(app, &mut peer, &format!("[-{id},[true]]"));
            assert!(log().contains("pane 2: its editor could not open the file"), "booleans are no answer to an open: {}", log());
            id += 2;
            assert_eq!(requests(&mut peer), [status(&["/d/b.txt", "/d/a.txt"], id - 1)]);
            let long = format!("[-{},[{}true]]", id - 1, "true,".repeat(1000));
            answer(app, &mut peer, &long);
            assert!(!app.editors.channels.contains_key(&2), "over the frame limit: the channel closes, as for any message");
            assert!(log().contains("pane 2: its editor's channel closed: a message over 4096 bytes"), "{}", log());
            assert_eq!(pencils(app), ["/d/a.txt"], "no change");
        });
    }

    #[test]
    fn an_editor_that_leaves_the_question_unanswered_is_asked_no_more_until_it_answers_anything() {
        with_app("status-quiet", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            answer(app, &mut peer, r#"[-1,"done"]"#);
            // From here the editor reads nothing, as one busy in `:!cargo build` for ten minutes.
            let next = |app: &App| app.editors.channels[&2].next();
            assert_eq!(next(app), 3, "the question after the open went");
            for _ in 0..20 {
                if let Some(c) = app.editors.channels.get_mut(&2)
                    && let Some(s) = c.sent.as_mut()
                {
                    s.1 = ago(ANSWER);
                }
                app.editors.asked.insert(2, ago(STATUS));
                app.tick_editor();
            }
            assert_eq!(next(app), 3, "given up once, and nothing asked after it");
            app.open_in_editor(PathBuf::from("/d/b.txt"), None, false);
            assert_eq!(next(app), 4, "a file you open still goes");
            assert_eq!(requests(&mut peer), [call("/d/a.txt", 0, 1), status(&["/d/a.txt"], 2), call("/d/b.txt", 0, 3)]);
            answer(app, &mut peer, "[-2,[true]]");
            assert!(pencils(app).is_empty(), "a late answer is passed over");
            answer(app, &mut peer, r#"[-3,"done"]"#);
            assert_eq!(requests(&mut peer), [status(&["/d/b.txt", "/d/a.txt"], 4)], "it answered: it is asked again");
        });
    }

    #[test]
    fn of_more_files_than_one_question_holds_the_one_sent_last_is_asked_about_first() {
        with_app("status-many", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            let e = &mut app.spaces[0].files.editors;
            e.opened.insert(2, (0..300).map(|i| PathBuf::from(format!("/d/{i:03}.txt"))).collect());
            e.shown.insert(2, PathBuf::from("/d/zz.txt"));
            app.tick_editor();
            let asked = requests(&mut peer);
            let paths = asked[0][2][0].as_array().unwrap();
            assert_eq!((paths.len(), paths[0].as_str(), paths[1].as_str()), (crate::esock::ASKED, Some("/d/zz.txt"), Some("/d/000.txt")), "256 at most, the file shown first");
        });
    }

    fn program(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
        path.into_iter().chain([PathBuf::from("/usr/bin"), PathBuf::from("/opt/homebrew/bin")]).map(|d| d.join(name)).find(|p| p.is_file())
    }

    /// A folder of its own right under /private/tmp: a socket's path in it stays well under 104 bytes.
    fn short_dir() -> PathBuf {
        let mut template = *b"/private/tmp/nerd-ed-XXXXXX\0";
        // SAFETY: a NUL-terminated template that mkdtemp rewrites in place.
        assert!(!unsafe { nix::libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null(), "a folder of its own");
        PathBuf::from(String::from_utf8_lossy(&template[..template.len() - 1]).into_owned())
    }

    /// Kills its editors' process groups, and those of every process below them (nvim's server has a group of its
    /// own), and removes its folder when dropped, so a failing run leaves nothing.
    struct Leaves(PathBuf, Vec<i32>);

    /// `pid` and everything below it, each with its group.
    fn kill_tree(pid: i32) {
        for p in std::iter::once(pid).chain(crate::transport::descendants(pid, 64)) {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(p), nix::sys::signal::Signal::SIGKILL);
            let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(p), nix::sys::signal::Signal::SIGKILL);
        }
    }

    impl Drop for Leaves {
        fn drop(&mut self) {
            for pid in &self.1 {
                kill_tree(*pid);
            }
            std::thread::sleep(Duration::from_millis(100));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A real editor on a terminal of its own, its output read into `output`; keys go in through `keys`.
    struct Ed {
        keys: Box<dyn Write + Send>,
        pid: i32,
        master: Box<dyn portable_pty::MasterPty + Send>,
        child: Box<dyn portable_pty::Child + Send + Sync>,
        output: Option<Receiver<Vec<u8>>>,
        /// The other end of the tab's shell pane beside a block editor.
        _tab: Option<UnixStream>,
    }

    impl Ed {
        fn keys(&mut self, bytes: &[u8]) {
            self.keys.write_all(bytes).unwrap();
            std::thread::sleep(Duration::from_millis(150));
        }

        /// What `expr` evaluates to in the editor, written to a file from normal mode.
        fn probe(&mut self, dir: &Path, expr: &str) -> String {
            let file = dir.join("probe");
            let _ = std::fs::remove_file(&file);
            self.keys(b"\x1b");
            self.keys(format!(":call writefile([({expr}) . ''], 'probe')\r").as_bytes());
            let until = Instant::now() + Duration::from_secs(10);
            while !file.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::fs::read_to_string(&file).unwrap_or_default().trim().to_string()
        }
    }

    /// `exe` with `args` in `dir`, `HOME` there too and nothing of the person's config.
    fn spawn(exe: &Path, args: &[String], dir: &Path, sock: Option<&Path>, leaves: &mut Leaves) -> Ed {
        use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
        let pair = NativePtySystem::default().openpty(PtySize { rows: 30, cols: 120, pixel_width: 0, pixel_height: 0 }).unwrap();
        let mut cmd = CommandBuilder::new(exe);
        cmd.args(args);
        cmd.cwd(dir);
        cmd.env_clear();
        cmd.env("HOME", dir);
        cmd.env("TERM", "xterm-256color");
        cmd.env("PATH", "/usr/bin:/bin");
        cmd.env("LANG", "en_US.UTF-8");
        if let Some(s) = sock {
            cmd.env("NERD_ESOCK", s);
        }
        let child = pair.slave.spawn_command(cmd).unwrap();
        let pid = child.process_id().unwrap() as i32;
        leaves.1.push(pid);
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (tx, output) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut b) {
                let _ = tx.send(b[..n].to_vec());
            }
        });
        let keys = pair.master.take_writer().unwrap();
        Ed { keys, pid, master: pair.master, child, output: Some(output), _tab: None }
    }

    /// Pane 2 of `app`, in the file block of a space whose tab holds a shell: `name` started as nerd starts it, on `file` in `dir`.
    fn real_pane(app: &mut App, name: &str, exe: &Path, dir: &Path, file: &str, channel: bool, leaves: &mut Leaves) -> Ed {
        use std::os::fd::FromRawFd;
        let argv = editor_argv("/bin/zsh", name, None, file, channel);
        let m = marker(&argv).unwrap();
        let mut ed = spawn(exe, &argv[m + 2..], dir, Some(&dir.join("e.sock")), leaves);
        // SAFETY: a fresh copy of the master's descriptor, owned by the File.
        let master = unsafe { std::fs::File::from_raw_fd(nix::libc::dup(ed.master.as_raw_fd().unwrap())) };
        let (mut pty, out) = Pty::fake(2, master);
        pty.child_pid = Some(ed.pid as u32);
        // The editor's output reaches its pane as nerd's reader brings it, so a pump answers what the editor asks.
        let output = ed.output.take().unwrap();
        std::thread::spawn(move || output.iter().try_for_each(|b| out.send(b)));
        let pane = Pane::new(2, Term::new(120, 30, 100), pty, dir.to_path_buf(), argv);
        let (shell, peer) = socket_pane(1, shell_argv());
        ed._tab = Some(peer);
        let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, shell)]), isolation_new: None };
        app.spaces.push(Space { name: None, cwd: dir.to_path_buf(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
        app.spaces.last_mut().unwrap().files.editors.add(pane);
        app.next_id = 3;
        if channel {
            app.editors.waiting.insert(2, Instant::now());
        }
        ed
    }

    fn wait(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let until = Instant::now() + Duration::from_secs(15);
        while !done(app) {
            assert!(Instant::now() < until, "{what}: {}", log());
            app.tick_editor();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Pane 2's editor answered everything it was sent.
    fn answered(app: &App) -> bool {
        app.editors.channels.get(&2).is_some_and(|c| c.sent.is_none()) && !app.editors.wanted.contains_key(&2)
    }

    fn open_and_wait(app: &mut App, path: &Path) {
        app.open_in_editor(path.to_path_buf(), None, false);
        wait(app, "the editor answered", answered);
        assert!(!log().contains("did not answer"), "{}", log());
    }

    fn exists_soon(p: &Path) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while !p.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        p.exists()
    }

    /// The swap file of `name` somewhere under `dir`: beside it for vim, under nvim's state folder for nvim.
    fn swap_of(dir: &Path, name: &str) -> bool {
        fn walk(d: &Path, end: &str) -> bool {
            std::fs::read_dir(d).into_iter().flatten().flatten().any(|e| {
                let p = e.path();
                if p.is_dir() { walk(&p, end) } else { p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(end)) }
            })
        }
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if walk(dir, &format!("{name}.swp")) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// A real editor started as nerd starts it takes files by its channel: one sent before it connected, a hostile
    /// name in normal mode, a file from insert mode with the buffer left modified, each in the current window; a file
    /// another editor holds or one with a crash's swap file opens read-only with its notice; and no open, failing or
    /// not, leaves nerd's SwapExists handler behind.
    fn by_channel(name: &str) {
        let Some(exe) = program(name) else { return };
        crate::session::tests::with_temp_state_dir(&format!("editor-real-{name}"), || {
            let dir = short_dir();
            let mut leaves = Leaves(dir.clone(), Vec::new());
            let mut app = App::new(Config { editor: "vim".into(), ..Config::default() });
            app.listen_editors(crate::esock::bind(&dir.join("e.sock")).unwrap());
            let mut ed = real_pane(&mut app, name, &exe, &dir, "notes.txt", true, &mut leaves);
            let odd = dir.join("a b%#|`touch hit`.txt");
            app.open_in_editor(odd.clone(), None, false);
            wait(&mut app, "connected, and the file sent before answered", answered);
            assert_eq!(app.notice, None, "{name}");
            assert!(log().contains("pane 2: its editor connected") && log().contains("file opened in the editor pane"), "{}", log());
            ed.keys(b":w\r");
            assert!(exists_soon(&odd), "{name}: the name as written");
            assert!(!dir.join("hit").exists(), "{name}: the backticks ran nothing");
            assert_eq!(ed.probe(&dir, "winnr('$') . tabpagenr('$')"), "11", "{name}: the current window, no split, no tab page");
            ed.keys(b":set wildignore=*.pyc,*/node_modules/*\r");
            std::fs::create_dir(dir.join("node_modules")).unwrap();
            open_and_wait(&mut app, &dir.join("x.pyc"));
            assert_eq!(ed.probe(&dir, "fnamemodify(bufname('%'), ':t')"), "x.pyc", "{name}: a name 'wildignore' matches");
            let module = dir.join("node_modules/m.js");
            open_and_wait(&mut app, &module);
            assert_eq!(ed.probe(&dir, "fnamemodify(bufname('%'), ':t') . argc() . argv(0)"), "m.js1notes.txt", "{name}: the argument list stays");
            ed.keys(b"ihello");
            let second = dir.join("second.txt");
            open_and_wait(&mut app, &second);
            assert_eq!(app.notice, None, "{name}: a file with no swap file is not read-only");
            assert_eq!(ed.probe(&dir, "len(filter(getbufinfo(), 'v:val.changed')) . fnamemodify(bufname('%'), ':t')"), "1second.txt", "{name}: from insert mode, the typed text kept unsaved");
            ed.keys(b":w\r");
            assert!(exists_soon(&second), "{name}");
            assert!(!module.exists(), "{name}: the text typed into the other file stays in its buffer");
            assert_eq!(ed.probe(&dir, "exists('#nerd_open_once#SwapExists')"), "0", "{name}: the handler went with the open");

            let mut holder = spawn(&exe, &["held.txt".to_string()], &dir, None, &mut leaves);
            holder.keys(b"ix");
            assert!(swap_of(&dir, "held.txt"), "{name}: the other editor's swap file");
            open_and_wait(&mut app, &dir.join("held.txt"));
            assert_eq!(app.notice.as_deref(), Some(READ_ONLY), "{name}: held by another");
            assert_eq!(ed.probe(&dir, "&readonly . exists('#nerd_open_once#SwapExists')"), "10", "{name}");

            let mut crashed = spawn(&exe, &["crash.txt".to_string()], &dir, None, &mut leaves);
            crashed.keys(b"ix\x1b:preserve\r");
            assert!(swap_of(&dir, "crash.txt"), "{name}: its swap file");
            kill_tree(crashed.pid);
            let _ = crashed.child.wait();
            app.notice = None;
            open_and_wait(&mut app, &dir.join("crash.txt"));
            assert_eq!(app.notice.as_deref(), Some(READ_ONLY), "{name}: a crash's swap file");
            assert_eq!(ed.probe(&dir, "&readonly . exists('#nerd_open_once#SwapExists')"), "10", "{name}");

            ed.keys(b"\x1b:set winfixbuf\r");
            open_and_wait(&mut app, &dir.join("fixed.txt"));
            assert!(log().contains("pane 2: its editor could not open the file"), "{name}: E1513: {}", log());
            assert_eq!(ed.probe(&dir, "exists('#nerd_open_once#SwapExists') . &winfixbuf"), "01", "{name}: an open that fails leaves no handler");
            ed.keys(b":set nowinfixbuf\r");

            // 'directory' without `//` names swap files by the file's name alone: another folder's same.txt is not this one.
            let swaps = dir.join("sw");
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::fs::create_dir(&swaps).unwrap();
            let mut other = spawn(&exe, &["--cmd".to_string(), format!("set directory={}", swaps.display()), "sub/same.txt".to_string()], &dir, None, &mut leaves);
            other.keys(b"ix");
            assert!(swap_of(&swaps, "same.txt"), "{name}: the other folder's file's swap file");
            ed.keys(format!(":set directory={}\r", swaps.display()).as_bytes());
            app.notice = None;
            open_and_wait(&mut app, &dir.join("same.txt"));
            assert_eq!(app.notice, None, "{name}: a swap file of another file of that name");
            assert_eq!(ed.probe(&dir, "&readonly . fnamemodify(bufname('%'), ':t')"), "0same.txt", "{name}");
            ed.keys(b":qa!\r");
            for e in [&mut holder, &mut other] {
                e.keys(b"\x1b:qa!\r");
            }
        });
    }

    /// A real editor started as nerd starts it says which of the files nerd sent it have unsaved changes: a file
    /// changed through its terminal, kept hidden when another opens, saved, and one no longer loaded.
    fn by_status(name: &str) {
        let Some(exe) = program(name) else { return };
        crate::session::tests::with_temp_state_dir(&format!("editor-status-{name}"), || {
            let dir = short_dir();
            let mut leaves = Leaves(dir.clone(), Vec::new());
            for f in ["a", "b"] {
                std::fs::write(dir.join(format!("{f}.txt")), format!("{f}\n")).unwrap();
            }
            let mut app = App::new(Config { editor: "vim".into(), ..Config::default() });
            app.listen_editors(crate::esock::bind(&dir.join("e.sock")).unwrap());
            let mut ed = real_pane(&mut app, name, &exe, &dir, "notes.txt", true, &mut leaves);
            app.spaces[0].files.editors.opened.insert(2, [dir.join("notes.txt")].into());
            let marked = |app: &App| -> Vec<String> {
                app.spaces[0].files.editors.modified.get(&2).into_iter().flatten().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
            };
            let ask_until = |app: &mut App, what: &str, want: &[&str]| {
                app.editors.asked.insert(2, ago(STATUS));
                wait(app, what, |a| marked(a) == want);
            };
            open_and_wait(&mut app, &dir.join("a.txt"));
            assert!(marked(&app).is_empty(), "{name}: opened, not changed");
            ed.keys(b"ihello\x1b");
            ask_until(&mut app, "the change typed into a.txt", &["a.txt"]);
            open_and_wait(&mut app, &dir.join("b.txt"));
            assert_eq!(marked(&app), ["a.txt"], "{name}: asked right after the open, a.txt kept hidden with its change");
            ed.keys(b":wa\r");
            ask_until(&mut app, "saved", &[]);
            ed.keys(b"ix\x1b");
            ask_until(&mut app, "the change typed into b.txt", &["b.txt"]);
            ed.keys(b":bwipeout!\r");
            ask_until(&mut app, "b.txt no longer loaded", &[]);
            // Through /tmp, a link to /private/tmp, a linked folder and a linked file: the editor may name each by its target.
            let via = Path::new("/tmp").join(dir.strip_prefix("/private/tmp").unwrap());
            std::fs::create_dir(dir.join("real")).unwrap();
            std::fs::write(dir.join("real/c.txt"), "c\n").unwrap();
            std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
            std::fs::write(dir.join("t.txt"), "t\n").unwrap();
            std::os::unix::fs::symlink(dir.join("t.txt"), dir.join("s.txt")).unwrap();
            open_and_wait(&mut app, &via.join("link/c.txt"));
            ed.keys(b"ix\x1b");
            ask_until(&mut app, "the change typed into a file through linked folders", &["c.txt"]);
            ed.keys(b":w\r");
            ask_until(&mut app, "saved through linked folders", &[]);
            open_and_wait(&mut app, &via.join("s.txt"));
            ed.keys(b"ix\x1b");
            ask_until(&mut app, "the change typed into a linked file", &["s.txt"]);
            // A loaded buffer named by a link to itself must not stop the answer: nvim's resolve() throws on it.
            std::os::unix::fs::symlink(dir.join("loop"), dir.join("loop")).unwrap();
            ed.keys(format!(":hide edit {}\r", dir.join("loop").display()).as_bytes());
            ed.keys(format!(":hide edit {}\r:w\r", dir.join("s.txt").display()).as_bytes());
            ask_until(&mut app, "saved beside a buffer named by a link loop", &[]);
            assert!(!log().contains("its editor's answer about modified files"), "{name}: {}", log());
            ed.keys(b":qa!\r");
        });
    }

    #[test]
    fn a_real_vim_says_which_files_it_has_unsaved() {
        by_status("vim");
    }

    #[test]
    fn a_real_vi_says_which_files_it_has_unsaved() {
        by_status("vi");
    }

    #[test]
    fn a_real_nvim_says_which_files_it_has_unsaved() {
        by_status("nvim");
    }

    #[test]
    fn a_real_vim_opens_files_sent_on_its_channel() {
        by_channel("vim");
    }

    #[test]
    fn a_real_vi_opens_files_sent_on_its_channel() {
        by_channel("vi");
    }

    #[test]
    fn a_real_nvim_opens_files_sent_on_its_channel() {
        by_channel("nvim");
    }

    /// An editor started without its bootstrap: `child` makes a process below it connect, which is refused; then
    /// `own` makes the editor connect itself, which is taken.
    fn only_the_editor_itself(name: &str, child: &str, own: &str) {
        let Some(exe) = program(name) else { return };
        crate::session::tests::with_temp_state_dir(&format!("editor-peer-{name}"), || {
            let dir = short_dir();
            let mut leaves = Leaves(dir.clone(), Vec::new());
            let mut app = App::new(Config { editor: "vim".into(), ..Config::default() });
            app.listen_editors(crate::esock::bind(&dir.join("e.sock")).unwrap());
            let mut ed = real_pane(&mut app, name, &exe, &dir, "notes.txt", false, &mut leaves);
            std::thread::sleep(Duration::from_millis(500));
            ed.keys(child.as_bytes());
            wait(&mut app, "the connection from below the editor refused", |a| a.editors.refused >= 1);
            assert!(!app.editors.channels.contains_key(&2), "{name}");
            ed.keys(b"\x1b");
            ed.keys(own.as_bytes());
            wait(&mut app, "the editor's own connection taken", |a| a.editors.channels.contains_key(&2));
            assert_eq!(app.editors.refused, 1, "{name}");
            ed.keys(b"\x1b:qa!\r");
        });
    }

    #[test]
    fn a_process_vim_starts_is_refused_and_vim_itself_is_taken() {
        only_the_editor_itself("vim", ":call job_start(['/usr/bin/nc', '-U', $NERD_ESOCK])\r", ":let g:c = ch_open('unix:' . $NERD_ESOCK, {'mode': 'json'})\r");
    }

    #[test]
    fn a_terminal_inside_nvim_is_refused_and_nvims_server_is_taken() {
        only_the_editor_itself("nvim", ":terminal /usr/bin/nc -U $NERD_ESOCK\r", ":lua vim.fn.sockconnect('pipe', os.getenv('NERD_ESOCK'), {rpc = true})\r");
    }

    /// An editor connected to one build is handed over with its channel's descriptor and next id; the next build
    /// adopts both and its open reaches the same editor.
    fn across_an_update(name: &str) {
        let Some(exe) = program(name) else { return };
        crate::session::tests::with_temp_state_dir(&format!("editor-update-{name}"), || {
            let dir = short_dir();
            let mut leaves = Leaves(dir.clone(), Vec::new());
            let mut old = App::new(Config { editor: "vim".into(), ..Config::default() });
            old.listen_editors(crate::esock::bind(&dir.join("e.sock")).unwrap());
            let mut ed = real_pane(&mut old, name, &exe, &dir, "notes.txt", true, &mut leaves);
            open_and_wait(&mut old, &dir.join("before.txt"));
            let panes = old.handover_panes(&[]).unwrap();
            let ph = panes.iter().find(|p| p.id == 2).unwrap().clone();
            assert!(ph.channel.is_some() && ph.channel_next == 3, "{name}: an open and the question after it: {ph:?}");
            let snapshot = old.snapshot();
            // What exec does to this build: its threads stop and nothing of it closes the descriptors handed over.
            old.editors.channels.clear();
            std::thread::sleep(Duration::from_millis(300));
            std::mem::forget(old);
            let h = crate::session::Handover {
                snapshot,
                panes,
                broker_fd: -1,
                broker_pid: 0,
                broker_protocol: 0,
                older: Vec::new(),
                listener_fd: -1,
                client: None,
                caps: Default::default(),
                clients: Vec::new(),
                next_id: 3,
                from: String::new(),
                hooks_since: 0,
                installing: None, installing_on: None, signalled_ms_ago: None,
            };
            let mut new = App::new(Config { editor: "vim".into(), ..Config::default() });
            assert!(new.adopt(&h, &[]));
            assert_eq!(new.editors.channels.get(&2).map(|c| c.next()), Some(3), "{name}: ids go on");
            let after = dir.join("after.txt");
            open_and_wait(&mut new, &after);
            assert_eq!(new.notice, None, "{name}");
            ed.keys(b"\x1b:w\r");
            assert!(exists_soon(&after), "{name}: the open reached the editor through the adopted channel");
            ed.keys(b":qa!\r");
        });
    }

    /// A pane whose terminal is one end of a socket pair: a real descriptor an Update can hand on. The other end comes back.
    fn socket_pane(id: PaneId, argv: Vec<String>) -> (Pane, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (pty, _) = Pty::fake(id, std::fs::File::from(std::os::fd::OwnedFd::from(ours)));
        (Pane::new(id, Term::new(80, 24, 100), pty, PathBuf::from("/private/tmp"), argv), theirs)
    }

    #[test]
    fn a_tab_editor_that_did_not_start_says_so_even_as_the_last_pane_of_a_space_with_block_editors() {
        with_app("last-editor-left", "vim", |app| {
            // An editor in a tab, as an older build started it.
            let (tab_editor, _peer) = socket_pane(7, editor_argv(&user_shell(), "vim", None, "/x", true));
            let t = app.tab_mut().unwrap();
            t.layout.split(Dir::Horizontal, 7);
            t.panes.insert(7, tab_editor);
            app.drop_pane(1, None);
            assert_eq!(app.spaces[0].tabs[0].layout.pane_ids(), [7], "the tab editor is the space's last pane");
            app.editors.started.insert(7, Instant::now());
            app.drop_pane(7, Some("code 127"));
            let notice = app.notice.clone().unwrap_or_default();
            assert!(notice.starts_with("the editor vim did not start (exit 127)"), "{notice}");
            assert!(app.pane(2).is_some() && app.spaces.len() == 1, "and the space stays for its block editor: {notice}");
        });
    }

    #[test]
    fn a_block_editor_keeps_its_channel_when_another_pane_closes() {
        with_app("block-forget", "vim", |app| {
            let (ed, _peer) = socket_pane(7, editor_argv(&user_shell(), "vim", None, "/x", true));
            app.spaces[0].files.editors.add(ed);
            let (ours, _editor) = UnixStream::pair().unwrap();
            app.editors.channels.insert(7, Channel::open(ours, Wire::Json, 1, 7, app.editors.tx.clone(), app.bell.clone()).unwrap());
            app.drop_pane(2, None);
            assert!(app.pane(2).is_none() && app.editors.channels.contains_key(&7), "only the closed pane's channel goes");
        });
    }

    #[test]
    fn a_block_editor_crosses_an_update_with_its_channel_and_a_shell_never_lands_in_the_block() {
        crate::session::tests::with_temp_state_dir("block-update", || {
            let mut old = App::new(Config { editor: "vim".into(), ..Config::default() });
            let (shell, _t1) = socket_pane(1, shell_argv());
            let (ed, _t2) = socket_pane(2, editor_argv(&user_shell(), "vim", None, "/x", true));
            // Nothing nerd does puts a shell in the block; a handover that names one must not bring it in.
            let (stray, _t3) = socket_pane(3, shell_argv());
            let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, shell)]), isolation_new: None };
            old.spaces.push(Space { name: None, cwd: "/private/tmp".into(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
            let e = &mut old.spaces[0].files.editors;
            e.add(ed);
            e.add(stray);
            e.layout.as_mut().unwrap().focus(2);
            e.opened.insert(2, [PathBuf::from("/x"), PathBuf::from("/y")].into());
            e.shown.insert(2, PathBuf::from("/y"));
            e.shown.insert(3, PathBuf::from("/z"));
            let (ours, _editor) = UnixStream::pair().unwrap();
            old.editors.channels.insert(2, Channel::open(ours, Wire::Json, 5, 2, old.editors.tx.clone(), old.bell.clone()).unwrap());
            let panes = old.handover_panes(&[]).unwrap();
            let ph = panes.iter().find(|p| p.id == 2).expect("the block editor is handed over").clone();
            assert!(ph.channel.is_some() && ph.channel_next == 5, "{ph:?}");
            let snapshot = old.snapshot();
            assert_eq!(snapshot.spaces[0].files.panes.len(), 2);
            // What exec does to this build: nothing of it closes the descriptors handed over.
            old.editors.channels.clear();
            std::mem::forget(old);
            let h = crate::session::Handover {
                snapshot: {
                    // An older build also handed over the file a selection opened in each editor: still read.
                    let mut v = serde_json::to_value(&snapshot).unwrap();
                    v["spaces"][0]["files"]["selected"] = serde_json::json!({"2": "/y"});
                    serde_json::from_value(v).unwrap()
                },
                panes,
                broker_fd: -1,
                broker_pid: 0,
                broker_protocol: 0,
                older: Vec::new(),
                listener_fd: -1,
                client: None,
                caps: Default::default(),
                clients: Vec::new(),
                next_id: 4,
                from: String::new(),
                hooks_since: 0,
                installing: None, installing_on: None, signalled_ms_ago: None,
            };
            let mut new = App::new(Config { editor: "vim".into(), ..Config::default() });
            assert!(new.adopt(&h, &[]));
            let e = &new.spaces[0].files.editors;
            assert_eq!(e.panes.keys().copied().collect::<Vec<_>>(), [2], "the editor came back, the shell did not");
            assert_eq!(e.layout.as_ref().map(|l| (l.pane_ids(), l.focused())), Some((vec![2], 2)));
            assert_eq!(e.opened.get(&2).map(|s| s.iter().cloned().collect::<Vec<_>>()), Some(vec![PathBuf::from("/x"), PathBuf::from("/y")]), "what it opened came along");
            let one = HashMap::from([(2, PathBuf::from("/y"))]);
            assert_eq!(e.shown, one, "what it shows, for no pane left behind");
            assert_eq!(new.editors.channels.get(&2).map(|c| c.next()), Some(5), "its channel and next id came with it");
            assert!(new.pane(1).is_some() && new.pane(3).is_none());
            assert!(new.all_panes().filter(|p| new.locate(p.id) == Some(Place::Files(0))).all(|p| started_editor(&p.argv)), "no shell in the block");
            let again = new.handover_panes(&[]).unwrap();
            assert!(again.iter().any(|p| p.id == 2 && p.channel.is_some()), "and it is handed on at the next Update");
            new.handover_failed();
            assert!(log().contains("block editor carried over: 1"), "{}", log());
        });
    }

    #[test]
    fn a_real_vim_keeps_its_channel_across_an_update() {
        across_an_update("vim");
    }

    #[test]
    fn a_real_nvim_keeps_its_channel_across_an_update() {
        across_an_update("nvim");
    }

    /// A real nvim started as a block editor asks its terminal for the ground and a status report as it starts, and
    /// says E1568 when the report is not back within 100 ms: nerd's pump answers both, so it starts without it.
    #[test]
    fn a_real_nvim_block_editor_hears_its_terminal_answer_as_it_starts() {
        let Some(exe) = program("nvim") else { return };
        crate::session::tests::with_temp_state_dir("editor-dsr", || {
            let dir = short_dir();
            let mut leaves = Leaves(dir.clone(), Vec::new());
            std::fs::write(dir.join("notes.txt"), "the notes\n").unwrap();
            let mut app = App::new(Config { editor: "vim".into(), ..Config::default() });
            app.listen_editors(crate::esock::bind(&dir.join("e.sock")).unwrap());
            let mut ed = real_pane(&mut app, "nvim", &exe, &dir, "notes.txt", true, &mut leaves);
            let screen = |app: &App| app.pane(2).map(|p| p.term.screen().contents()).unwrap_or_default();
            let until = Instant::now() + Duration::from_secs(15);
            let mut drawn: Option<Instant> = None;
            while drawn.is_none_or(|d| d.elapsed() < Duration::from_millis(500)) {
                assert!(Instant::now() < until, "nvim did not draw its file and connect: {}\n{}", screen(&app), log());
                app.pump_pty(crate::app::PUMP_BUDGET);
                app.tick_editor();
                if drawn.is_none() && screen(&app).contains("the notes") && app.editors.channels.contains_key(&2) {
                    drawn = Some(Instant::now());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!screen(&app).contains("E1568"), "{}", screen(&app));
            ed.keys(b"\x1b:qa!\r");
        });
    }

    #[test]
    fn an_editor_pane_that_leaves_with_an_error_at_once_says_its_editor_did_not_start() {
        with_app("left", "nvim -u NONE", |app| {
            app.editors.started.insert(2, Instant::now());
            app.drop_pane(2, Some("code 127"));
            assert_eq!(app.notice.as_deref(), Some("the editor nvim did not start (exit 127)"));
            assert!(app.editors.started.is_empty(), "forgotten with its pane");
        });
        with_app("left-cases", "nvim", |app| {
            let notice = |app: &mut App, id: PaneId, started: Instant, how: &str| {
                app.notice = None;
                app.editors.started.insert(id, started);
                app.editor_left(id, how);
                app.notice.take()
            };
            assert_eq!(notice(app, 2, Instant::now(), "signal 9 (SIGKILL)").as_deref(), Some("the editor nvim did not start (signal 9 (SIGKILL))"));
            assert_eq!(notice(app, 2, Instant::now(), "code 0"), None, "a clean exit");
            assert_eq!(notice(app, 2, ago(Duration::from_secs(3)), "code 127"), None, "after 2 s it was running");
            assert_eq!(notice(app, 2, Instant::now(), "an older broker does not say how"), None);
            assert_eq!(notice(app, 1, Instant::now(), "code 127"), None, "not an editor pane");
        });
    }

    /// A folder with `src/x.rs` in it, the file editor 2 holds, as a path that is not canonical.
    fn held_file(app: &mut App, tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nerd-d9-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/x.rs"), "fn main() {}\n").unwrap();
        app.spaces[0].files.editors.opened.insert(2, [dir.join("src/../src/x.rs")].into());
        (dir.canonicalize().unwrap(), dir.join("src/x.rs").canonicalize().unwrap())
    }

    /// The notice once the probe brings pane 1's hook files, read again as `events`.
    fn hook_said(app: &mut App, events: &str, n: u64) -> Option<String> {
        let activity = crate::hook::parse_activity(events, "");
        let key = [Some((std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(n), n)), None];
        app.notice = None;
        app.apply_foregrounds(vec![Probed { id: 1, fg: None, hook: None, session: None, key, activity: Some(activity), free: false, cwd: None, mtimes: Vec::new() }]);
        app.notice.take()
    }

    #[test]
    fn an_agent_s_edit_of_a_file_a_block_editor_holds_gives_one_notice_and_the_editor_is_sent_nothing() {
        with_app("d9-hook", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            let (dir, _) = held_file(app, "hook");
            let p = app.pane_mut(1).unwrap();
            (p.agent, p.cwd) = (Some("claude".into()), dir.clone());
            let now = crate::hook::now();
            let old = app.editors.since - 100;
            let mut events = format!("{old}\t-\tstart\tt0\tEdit\tsrc/x.rs\t\n{old}\t-\tok\tt0\tdone\n");
            assert_eq!(hook_said(app, &events, 1), None, "an edit that ended before this server started is no news");
            events += &format!("{now}\t-\tstart\tt1\tRead\tsrc/x.rs\t\n{now}\t-\tok\tt1\tread\n{now}\t-\tstart\tt2\tEdit\tsrc/x.rs\t\n");
            assert_eq!(hook_said(app, &events, 2), None, "a read, and an edit not ended yet");
            events += &format!("{now}\t-\tok\tt2\tdone\n");
            let said = "x.rs was changed by Claude Code; vim may still show the old text until you reload it with :e";
            assert_eq!(hook_said(app, &events, 3).as_deref(), Some(said));
            events += &format!("{now}\t-\tturn\n");
            assert_eq!(hook_said(app, &events, 4), None, "once per change");
            events += &format!("{now}\ta1\tstart\tt3\tWrite\t{}/src/other.rs\t\n{now}\ta1\tok\tt3\tdone\n", dir.display());
            assert_eq!(hook_said(app, &events, 5), None, "a file no editor holds");
            events += &format!("{now}\ta1\tstart\tt4\tMultiEdit\t{}/src/x.rs\t\n{now}\ta1\tfail\tt4\tno\n", dir.display());
            assert_eq!(hook_said(app, &events, 6), None, "a call that failed changed nothing");
            events += &format!("{now}\ta1\tstart\tt5\tMultiEdit\t{}/src/x.rs\t\n{now}\ta1\tok\tt5\tdone\n", dir.display());
            assert_eq!(hook_said(app, &events, 7).as_deref(), Some(said), "a subagent's");
            tick_for(app, Duration::from_millis(50));
            assert!(requests(&mut peer).iter().all(|r| r[1] == "NerdModified"), "no file is sent to the editor: it is only asked which files are modified");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// One look of the probe, now: editor 2's `file` last changed at `m`, and pane 1's hook files read as `events`.
    fn look(app: &mut App, file: &Path, m: SystemTime, events: Option<(&str, u64)>) -> Option<String> {
        let mut found = Vec::new();
        if let Some((events, n)) = events {
            let key = [Some((SystemTime::UNIX_EPOCH + Duration::from_secs(n), n)), None];
            found.push(Probed { id: 1, fg: None, hook: None, session: None, key, activity: Some(crate::hook::parse_activity(events, "")), free: false, cwd: None, mtimes: Vec::new() });
        }
        found.push(Probed { id: 2, fg: None, hook: None, session: None, key: [None, None], activity: None, free: false, cwd: None, mtimes: vec![(file.to_path_buf(), Some(m), SystemTime::now())] });
        app.notice = None;
        app.apply_foregrounds(found);
        app.notice.take()
    }

    /// Pane `id` runs `agent`, in `state`.
    fn work(app: &mut App, id: PaneId, agent: &str, state: AgentState) {
        let p = app.pane_mut(id).unwrap();
        p.agent = Some(agent.into());
        p.term.set_hook_state(Some(state));
        p.term.tick_state();
    }

    const BY_CODEX: &str = "x.rs changed on disk while Codex was working; vim may still show the old text until you reload it with :e";
    const BY_CLAUDE: &str = "x.rs was changed by Claude Code; vim may still show the old text until you reload it with :e";

    #[test]
    fn a_newer_time_of_change_while_an_agent_works_gives_one_notice_unless_the_person_typed_since_the_look_before() {
        with_app("d9-mtime", "vim", |app| {
            let (dir, file) = held_file(app, "mtime");
            assert_eq!(app.spaces[0].files.editors.files_of(2).len(), 1, "the probe is asked about the file editor 2 holds");
            let after_a_save = || std::thread::sleep(SAVE + Duration::from_millis(100));
            let said = Some(BY_CODEX.to_string());
            work(app, 1, "codex", AgentState::Working);
            let old = SystemTime::now() - Duration::from_secs(3600);
            assert_eq!(look(app, &file, old, None), None, "the first look only learns the time");
            app.pane_mut(2).unwrap().pty.write(b"j");
            after_a_save();
            assert_eq!(look(app, &file, old, None), None, "a key an hour after the last change; nothing changed");
            let codex = SystemTime::now();
            assert_eq!(look(app, &file, codex, None), None, "a change waits one look for a hook that may name it");
            assert_eq!(look(app, &file, codex, None), said, "the agent's change after the person's key is told");
            assert_eq!(look(app, &file, codex, None), None, "once per change");
            app.pane_mut(2).unwrap().pty.write(b":w\r");
            let saved = SystemTime::now();
            assert_eq!(look(app, &file, saved, None), None);
            assert_eq!(look(app, &file, saved, None), None, "a key since the look before came with the change: the person's own save");
            after_a_save();
            assert_eq!(look(app, &file, saved, None), None);
            let again = SystemTime::now();
            assert_eq!(look(app, &file, again, None), None);
            assert_eq!(look(app, &file, again, None), said, "the next change without keys is told");
            work(app, 1, "codex", AgentState::Idle);
            let idle = SystemTime::now();
            assert_eq!((look(app, &file, idle, None), look(app, &file, idle, None)), (None, None), "no agent at work");
            work(app, 1, "claude", AgentState::Working);
            let claude = SystemTime::now();
            assert_eq!((look(app, &file, claude, None), look(app, &file, claude, None)), (None, None), "an agent whose hook names files is told by its hook");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn claude_code_s_edit_while_codex_works_in_the_same_space_is_told_as_claude_code_s() {
        with_app("d9-both", "vim", |app| {
            let (dir, file) = held_file(app, "both");
            let (pty, _out) = Pty::fake(3, std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap());
            app.spaces[0].tabs[0].panes.insert(3, Pane::new(3, Term::new(80, 24, 100), pty, dir.clone(), shell_argv()));
            work(app, 3, "codex", AgentState::Working);
            work(app, 1, "claude", AgentState::Working);
            app.pane_mut(1).unwrap().cwd = dir.clone();
            let now = crate::hook::now();
            let edit = |n: u32| format!("{now}\t-\tstart\tt{n}\tEdit\tsrc/x.rs\t\n{now}\t-\tok\tt{n}\tdone\n");
            let (said, codex) = (Some(BY_CLAUDE.to_string()), Some(BY_CODEX.to_string()));
            assert_eq!(look(app, &file, SystemTime::now() - Duration::from_secs(3600), None), None, "the first look only learns the time");
            let one = SystemTime::now();
            assert_eq!(look(app, &file, one, Some((&edit(1), 1))), said, "the hook and the time of change in one round");
            assert_eq!(look(app, &file, one, None), None, "the time of change is never told as Codex's after it");
            app.editors.hooked.clear();
            let two = SystemTime::now();
            assert_eq!(look(app, &file, two, None), None, "a change seen before its hook ended waits a look");
            assert_eq!(look(app, &file, two, Some((&(edit(1) + &edit(2)), 2))), said, "the hook names it: Claude Code's");
            assert_eq!(look(app, &file, two, None), None, "and never Codex's");
            app.editors.hooked.clear();
            let three = SystemTime::now();
            assert_eq!(look(app, &file, three, None), None);
            assert_eq!(look(app, &file, three, None), codex, "a change no hook names, past the hook's time, is the working agent's");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn a_key_just_before_the_look_before_still_counts_as_the_person_s_save() {
        with_app("d9-save", "vim", |app| {
            let (dir, file) = held_file(app, "save");
            work(app, 1, "codex", AgentState::Working);
            let old = SystemTime::now() - Duration::from_secs(3600);
            assert_eq!(look(app, &file, old, None), None);
            app.pane_mut(2).unwrap().pty.write(b":w\r");
            assert_eq!(look(app, &file, old, None), None, "the look comes a moment after the key, before the save reached the disk");
            let saved = SystemTime::now();
            assert_eq!((look(app, &file, saved, None), look(app, &file, saved, None)), (None, None), "the save that landed after that look is the person's");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn a_file_held_under_two_spellings_is_one_file_to_the_time_of_change_check() {
        with_app("d9-twice", "vim", |app| {
            let (dir, file) = held_file(app, "twice");
            work(app, 1, "codex", AgentState::Working);
            let twice = |app: &mut App, m: SystemTime| {
                let now = SystemTime::now();
                app.notice = None;
                app.apply_foregrounds(vec![Probed { id: 2, fg: None, hook: None, session: None, key: [None, None], activity: None, free: false, cwd: None, mtimes: vec![(file.clone(), Some(m), now), (file.clone(), Some(m), now)] }]);
                app.notice.take()
            };
            assert_eq!(twice(app, SystemTime::now() - Duration::from_secs(3600)), None);
            let changed = SystemTime::now();
            assert_eq!(twice(app, changed), None, "the second spelling does not tell at once what the first saw");
            assert_eq!(twice(app, changed), Some(BY_CODEX.to_string()), "told at the next look");
            assert_eq!(twice(app, changed), None, "once");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// An App with shell pane 1 (agent `agent`, in the temp folder) and block editor 2 holding `src/x.rs` of a new folder.
    fn with_held(tag: &str, agent: &str) -> (App, PathBuf, PathBuf, UnixStream, UnixStream) {
        let mut app = App::new(Config { editor: "vim".into(), ..Config::default() });
        let (shell, t1) = socket_pane(1, shell_argv());
        let (ed, t2) = socket_pane(2, editor_argv(&user_shell(), "vim", None, "/x", true));
        let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, shell)]), isolation_new: None };
        app.spaces.push(Space { name: None, cwd: "/private/tmp".into(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
        app.spaces[0].files.editors.add(ed);
        let (dir, file) = held_file(&mut app, tag);
        app.pane_mut(1).unwrap().agent = Some(agent.into());
        (app, dir, file, t1, t2)
    }

    /// `old`'s panes handed over to a new build, as an Update does.
    fn updated(mut old: App) -> App {
        let panes = old.handover_panes(&[]).unwrap();
        let h = crate::session::Handover {
            snapshot: serde_json::from_slice(&serde_json::to_vec(&old.snapshot()).unwrap()).unwrap(),
            panes: serde_json::from_slice(&serde_json::to_vec(&panes).unwrap()).unwrap(),
            broker_fd: -1,
            broker_pid: 0,
            broker_protocol: 0,
            older: Vec::new(),
            listener_fd: -1,
            client: None,
            caps: Default::default(),
            clients: Vec::new(),
            next_id: 3,
            from: String::new(),
            hooks_since: old.hooks_since(),
            installing: None, installing_on: None, signalled_ms_ago: None,
        };
        std::mem::forget(old);
        let mut new = App::new(Config { editor: "vim".into(), ..Config::default() });
        assert!(new.adopt(&h, &[]));
        new
    }

    #[test]
    fn a_change_seen_just_before_an_update_is_told_after_it_and_a_hook_s_word_still_counts() {
        crate::session::tests::with_temp_state_dir("d9-update-looks", || {
            let (mut old, dir, file, _t1, _t2) = with_held("update-looks", "codex");
            work(&mut old, 1, "codex", AgentState::Working);
            assert_eq!(look(&mut old, &file, SystemTime::now() - Duration::from_secs(3600), None), None);
            let changed = SystemTime::now();
            assert_eq!(look(&mut old, &file, changed, None), None, "seen in the last look before the Update");
            let mut new = updated(old);
            assert_eq!(look(&mut new, &file, changed, None), Some(BY_CODEX.to_string()), "told by the build after it");
            let _ = std::fs::remove_dir_all(&dir);

            let (mut old, dir, file, _t1, _t2) = with_held("update-hooked", "claude");
            old.pane_mut(1).unwrap().cwd = dir.clone();
            let now = crate::hook::now();
            assert_eq!(look(&mut old, &file, SystemTime::now() - Duration::from_secs(3600), None), None);
            let edit = format!("{now}\t-\tstart\tt1\tEdit\tsrc/x.rs\t\n{now}\t-\tok\tt1\tdone\n");
            assert!(hook_said(&mut old, &edit, 1).is_some(), "the hook named the file before the Update");
            let mut new = updated(old);
            work(&mut new, 1, "codex", AgentState::Working);
            let changed = SystemTime::now();
            assert_eq!((look(&mut new, &file, changed, None), look(&mut new, &file, changed, None)), (None, None), "its change stays the hook's after it");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn a_hook_change_read_before_an_update_is_not_told_again_and_one_ended_since_the_last_read_is() {
        crate::session::tests::with_temp_state_dir("d9-update", || {
            let mut old = App::new(Config { editor: "vim".into(), ..Config::default() });
            let (shell, _t1) = socket_pane(1, shell_argv());
            let (ed, _t2) = socket_pane(2, editor_argv(&user_shell(), "vim", None, "/x", true));
            let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, shell)]), isolation_new: None };
            old.spaces.push(Space { name: None, cwd: "/private/tmp".into(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
            old.spaces[0].files.editors.add(ed);
            let (dir, _) = held_file(&mut old, "update");
            old.pane_mut(1).unwrap().agent = Some("claude".into());
            let now = crate::hook::now();
            old.editors.since = now - 60;
            let edit = |n: u32, at: u64| format!("{at}\t-\tstart\tt{n}\tEdit\t{}/src/x.rs\t\n{at}\t-\tok\tt{n}\tdone\n", dir.display());
            let read = edit(1, now - 5);
            assert!(hook_said(&mut old, &read, 1).is_some(), "the build before told the change it read");
            let panes = old.handover_panes(&[]).unwrap();
            assert_eq!(panes.iter().find(|p| p.id == 1).map(|p| p.wrote.len()), Some(1), "and hands over that it read it");
            let h = crate::session::Handover {
                snapshot: serde_json::from_slice(&serde_json::to_vec(&old.snapshot()).unwrap()).unwrap(),
                panes,
                broker_fd: -1,
                broker_pid: 0,
                broker_protocol: 0,
                older: Vec::new(),
                listener_fd: -1,
                client: None,
                caps: Default::default(),
                clients: Vec::new(),
                next_id: 3,
                from: String::new(),
                hooks_since: old.hooks_since(),
                installing: None, installing_on: None, signalled_ms_ago: None,
            };
            std::mem::forget(old);
            let mut new = App::new(Config { editor: "vim".into(), ..Config::default() });
            assert!(new.adopt(&h, &[]));
            assert_eq!(hook_said(&mut new, &read, 2), None, "a change the build before read is not told again");
            let unread = read + &edit(2, now - 3);
            assert!(hook_said(&mut new, &unread, 3).is_some(), "one that ended after its last read, seconds before this build started, is told");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
