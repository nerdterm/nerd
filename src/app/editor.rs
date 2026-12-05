//! Open in editor: a file from the tree goes to an editor nerd started, as a request on that editor's channel, or
//! into a new editor pane. nerd never types into an editor.

use std::os::fd::RawFd;
use std::sync::mpsc::{Receiver, Sender};

use super::*;
use super::commands::CONTROL_NAME;
use crate::esock::{Channel, Hello, Opened, Said, Wire};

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
/// Connections waiting for their pane's pid at once.
const HELD: usize = 8;
const ACCOUNT: &str = "Open in editor: not beside another account's pane";
const READ_ONLY: &str = "opened read-only: it has a swap file (another vim, or one that crashed)";
/// Where nvim and vim are looked for in place of an editor nerd does not support.
const DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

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

fn kind_of(word: Option<&str>) -> Option<EditorKind> {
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

/// The editor to start: `setting`, else `env` (EDITOR), else vi; one nerd does not support gives way to nvim when
/// `find` finds it, else vim, and the notice says so.
pub(super) fn editor_setting(setting: &str, env: &str, find: impl Fn(&str) -> Option<PathBuf>) -> (String, Option<String>) {
    let s = [setting, env].into_iter().find(|s| !s.trim().is_empty()).unwrap_or("vi");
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

/// The editors nerd started, their channels, and the file each one should open next.
pub(super) struct Editors {
    /// When each editor pane started: an early exit says its editor did not start.
    started: HashMap<PaneId, Instant>,
    /// Editor panes not connected yet, and since when.
    waiting: HashMap<PaneId, Instant>,
    channels: HashMap<PaneId, Channel>,
    /// The latest file an editor should open, waiting behind the request in flight or for the editor to connect.
    wanted: HashMap<PaneId, (String, Option<u32>)>,
    /// Connections that came before their pane's pid was known.
    held: Vec<Hello>,
    tx: Sender<Said>,
    rx: Receiver<Said>,
    /// The editor socket listens: editors started now are told to connect.
    on: bool,
    /// The notice that an editor is not supported was shown.
    told: bool,
    #[cfg(test)]
    refused: usize,
}

impl Editors {
    pub(super) fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Editors {
            started: HashMap::new(),
            waiting: HashMap::new(),
            channels: HashMap::new(),
            wanted: HashMap::new(),
            held: Vec::new(),
            tx,
            rx,
            on: false,
            told: false,
            #[cfg(test)]
            refused: 0,
        }
    }

    pub(super) fn forget(&mut self, live: &std::collections::HashSet<PaneId>) {
        self.started.retain(|p, _| live.contains(p));
        self.waiting.retain(|p, _| live.contains(p));
        self.channels.retain(|p, _| live.contains(p));
        self.wanted.retain(|p, _| live.contains(p));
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
    }

    /// Editors connect to `listener` from now on.
    pub fn listen_editors(&mut self, listener: std::os::unix::net::UnixListener) {
        crate::esock::listen(listener, self.editors.tx.clone(), self.bell.clone());
        self.editors.on = true;
    }

    /// Open in editor: into the tab's editor, unless `new`, else in a new editor pane right of the active one.
    pub(super) fn open_in_editor(&mut self, path: PathBuf, line: Option<u32>, new: bool) {
        self.focus = Focus::Panes;
        self.set_tree_zoom(false);
        let path = std::path::absolute(&path).unwrap_or(path).to_string_lossy().into_owned();
        if path.chars().any(char::is_control) {
            self.notice = Some(CONTROL_NAME.into());
            return;
        }
        let opened = match self.editor_target().filter(|_| !new) {
            Some(id) => {
                self.editors.wanted.insert(id, (path.clone(), line));
                self.editor_send(id);
                self.focus_pane(id);
                self.dirty = true;
                true
            }
            None => self.editor_pane(&path, line),
        };
        if opened {
            self.plugins.emit(crate::plugins::Event::FileChosen { path: path.into() });
        }
    }

    /// The focused pane when it is an editor nerd started that is connected or still waiting to, else the newest such pane in the tab.
    pub(super) fn editor_target(&self) -> Option<PaneId> {
        let t = self.tab()?;
        let reachable = |id: &PaneId| self.editors.channels.contains_key(id) || (self.editors.on && self.editors.waiting.contains_key(id));
        let takes = |id: &PaneId| reachable(id) && t.panes.get(id).is_some_and(|p| editor_kind(&p.argv).is_some());
        let focused = t.layout.focused();
        if takes(&focused) {
            return Some(focused);
        }
        t.panes.keys().copied().filter(takes).max()
    }

    /// A new pane right of the active one, its editor on `path`; false when none started.
    fn editor_pane(&mut self, path: &str, line: Option<u32>) -> bool {
        let Some(t) = self.tab() else { return false };
        let from = t.layout.focused();
        let Some(cwd) = t.panes.get(&from).map(|p| p.cwd.clone()) else { return false };
        let iso = self.isolation_for_new(self.active, self.spaces.get(self.active).map(|sp| sp.active_tab), Some(from));
        // The account's wrapper runs that account's login shell instead of this argv.
        if matches!(iso.files, crate::policy::Files::Account(_)) {
            self.notice = Some(ACCOUNT.into());
            return false;
        }
        let (setting, unsupported) = editor_setting(&self.cfg.editor, &std::env::var("EDITOR").unwrap_or_default(), found);
        let argv = editor_argv(&user_shell(), &setting, line, path, self.editors.on);
        let Some(pane) = self.spawn_pane(cwd, argv, iso) else { return false };
        let id = pane.id;
        let Some(t) = self.tab_mut() else { return false };
        t.layout.split(Dir::Horizontal, id);
        t.panes.insert(id, pane);
        let now = Instant::now();
        self.editors.started.insert(id, now);
        if self.editors.on {
            self.editors.waiting.insert(id, now);
        } else {
            self.editor_unreachable(id, "its editor gets no channel: the editor socket is off");
        }
        self.tell_unsupported(unsupported);
        self.dirty = true;
        crate::log::info("file opened in a new editor pane");
        true
    }

    /// The notice of an editor nerd does not support, once per server.
    fn tell_unsupported(&mut self, notice: Option<String>) {
        if let Some(n) = notice
            && !std::mem::replace(&mut self.editors.told, true)
        {
            self.notice = Some(n);
        }
    }

    /// Sends the file the editor should open, unless a request is in flight or it has not connected.
    fn editor_send(&mut self, id: PaneId) {
        let Some(c) = self.editors.channels.get_mut(&id) else { return };
        if c.sent.is_some() {
            return;
        }
        let Some((path, line)) = self.editors.wanted.remove(&id) else { return };
        c.open_file(&path, line);
        crate::log::info("file sent to the editor pane");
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
            crate::log::warn(&format!("pane {id}: its editor did not answer an open within {} s", ANSWER.as_secs()));
            self.editor_send(id);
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
    fn editor_reply(&mut self, pane: PaneId, conn: u64, id: u32, result: Opened) -> bool {
        let Some(c) = self.editors.channels.get_mut(&pane).filter(|c| c.conn() == conn) else { return false };
        if c.sent.map(|(sent, _)| sent) != Some(id) {
            return false;
        }
        c.sent = None;
        let changed = match result {
            Opened::Done => {
                crate::log::info("file opened in the editor pane");
                false
            }
            Opened::ReadOnly => {
                crate::log::info("file opened read-only in the editor pane: it has a swap file");
                self.notice = Some(READ_ONLY.into());
                true
            }
            Opened::Error => {
                crate::log::warn(&format!("pane {pane}: its editor could not open the file"));
                false
            }
        };
        self.editor_send(pane);
        changed
    }

    fn editor_gone(&mut self, pane: PaneId, conn: u64, why: Option<String>) -> bool {
        if !self.editors.channels.get(&pane).is_some_and(|c| c.conn() == conn) {
            return false;
        }
        self.editors.channels.remove(&pane);
        match why {
            None => crate::log::info(&format!("pane {pane}: its editor's channel ended")),
            Some(w) => self.editor_unreachable(pane, &format!("its editor's channel closed: {w}")),
        }
        false
    }

    /// An editor pane nerd cannot send files to any more, or never could: the next file gets a new editor pane.
    fn editor_unreachable(&mut self, id: PaneId, why: &str) {
        crate::log::warn(&format!("pane {id}: {why}"));
    }

    /// The notice that the pane's editor did not connect while it was waiting for its own connection.
    fn not_connected(&mut self, id: PaneId) -> bool {
        crate::log::warn(&format!("pane {id}: its editor did not connect within {} s", START.as_secs()));
        let Some(word) = self.pane(id).and_then(|p| marker(&p.argv).and_then(|m| p.argv.get(m + 1))).cloned() else { return false };
        self.notice = Some(format!("the editor {word} did not connect; files open in it only when it does"));
        true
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;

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
        assert_eq!(editor_setting("", "", both), ("vi".into(), None), "nothing set: vi");
        assert_eq!(editor_setting("  ", "nvim -u NONE", both), ("nvim -u NONE".into(), None), "EDITOR");
        assert_eq!(editor_setting("/usr/bin/vim", "hx", both), ("/usr/bin/vim".into(), None), "the setting first");
        assert_eq!(editor_setting("hx", "", both), ("/opt/homebrew/bin/nvim".into(), Some("the editor hx is not supported; using nvim".into())));
        assert_eq!(editor_setting("", "code -w", vim_only), ("/usr/bin/vim".into(), Some("the editor code is not supported; using vim".into())));
        assert_eq!(editor_setting("nano", "", |_| None).0, "vim");
    }

    /// Pane 1 a shell, focused, and pane 2 an editor pane of `setting` just started, waiting for its connection, on
    /// terminals that go nowhere; the editor socket is on.
    fn with_app(tag: &str, setting: &str, f: impl FnOnce(&mut App)) {
        crate::session::tests::with_temp_state_dir(&format!("editor-{tag}"), || {
            let null = || std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
            let mut app = App::new(Config::default());
            app.cfg.editor = "vim".into();
            let (shell, _shell_out) = Pty::fake(1, null());
            let (editor, _editor_out) = Pty::fake(2, null());
            let dir = PathBuf::from("/private/tmp");
            let one = Pane::new(1, Term::new(80, 24, 100), shell, dir.clone(), shell_argv());
            let two = Pane::new(2, Term::new(80, 24, 100), editor, dir.clone(), editor_argv(&user_shell(), setting, None, "/x", true));
            let mut layout = Layout::new(1);
            layout.split(Dir::Horizontal, 2);
            layout.focus(1);
            let tab = Tab { name: None, layout, panes: HashMap::from([(1, one), (2, two)]), isolation_new: None };
            app.spaces.push(Space { name: None, cwd: dir, tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
            app.next_id = 3;
            app.editors.on = true;
            app.editors.waiting.insert(2, Instant::now());
            f(&mut app);
        });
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
            assert_eq!(app.tab().unwrap().layout.focused(), 2, "the editor has the keys");
            assert_eq!(requests(&mut peer), [serde_json::json!(["call", "NerdOpen", ["/d/0.txt", 0], -1])], "the first alone");
            peer.write_all(br#"[-1,"done"]"#).unwrap();
            tick_for(app, Duration::from_millis(100));
            assert_eq!(requests(&mut peer), [serde_json::json!(["call", "NerdOpen", ["/d/49.txt", 0], -2])], "then the latest, and nothing between");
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
            assert_eq!(requests(&mut peer), [serde_json::json!(["call", "NerdOpen", ["/d/b.txt", 3], -2])], "the next one goes");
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

    #[test]
    fn a_message_past_the_limits_closes_the_channel_and_the_next_file_gets_a_new_pane() {
        with_app("broken", "nvim", |app| {
            let mut peer = fake_channel(app, Wire::Msgpack);
            peer.write_all(&[0x91; 64]).unwrap();
            tick_for(app, Duration::from_millis(200));
            assert!(!app.editors.channels.contains_key(&2), "closed");
            assert_eq!(app.notice, None, "no notice: its words are not decided yet");
            assert!(log().contains("pane 2: its editor's channel closed: a message nested over 8 deep"), "{}", log());
            let mut b = [0u8; 1];
            assert!(matches!(peer.read(&mut b), Ok(0)), "the other end sees it closed");
            assert_eq!(app.editor_target(), None, "an editor nerd can no longer reach takes no file");
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert!(tried(app, "vim", Path::new("/d/a.txt"), true), "{:?}", app.notice);
        });
    }

    #[test]
    fn an_answer_or_an_end_from_a_connection_that_was_replaced_is_passed_over() {
        with_app("stale", "vim", |app| {
            let mut peer = fake_channel(app, Wire::Json);
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert_eq!(requests(&mut peer).len(), 1);
            let conn = app.editors.channels[&2].conn();
            app.editors.tx.send(Said::Reply { pane: 2, conn: conn + 1000, id: 1, result: Opened::ReadOnly }).unwrap();
            app.editors.tx.send(Said::Gone { pane: 2, conn: conn + 1000, why: Some("x".into()) }).unwrap();
            app.tick_editor();
            assert_eq!(app.notice, None);
            assert!(app.editors.channels.get(&2).is_some_and(|c| c.sent.is_some()), "still connected, the request still in flight");
            app.editors.tx.send(Said::Reply { pane: 2, conn, id: 1, result: Opened::ReadOnly }).unwrap();
            app.tick_editor();
            assert_eq!(app.notice.as_deref(), Some(READ_ONLY), "the same answer on its own connection");
        });
    }

    #[test]
    fn a_peer_started_after_its_connection_was_accepted_is_refused() {
        with_app("reused", "vim", |app| {
            let me = std::process::id() as i32;
            app.tab_mut().unwrap().panes.get_mut(&2).unwrap().pty.child_pid = Some(me as u32);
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
    fn an_editor_that_did_not_connect_within_two_seconds_gets_one_notice_and_its_file_when_it_does() {
        with_app("waiting", "vim -u NONE", |app| {
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert_eq!(app.editors.wanted.get(&2), Some(&("/d/a.txt".to_string(), None)), "it waits for the editor");
            app.tick_editor();
            assert_eq!(app.notice, None, "not yet");
            app.editors.waiting.insert(2, ago(START));
            assert!(app.tick_editor());
            assert_eq!(app.notice.as_deref(), Some("the editor vim did not connect; files open in it only when it does"));
            assert!(log().contains("pane 2: its editor did not connect within 2 s"), "{}", log());
            app.notice = None;
            app.tick_editor();
            assert_eq!(app.notice, None, "once");
            assert_eq!(app.editor_target(), None, "no longer waiting: the next file gets a new pane");
            let mut peer = fake_channel(app, Wire::Json);
            app.editor_send(2);
            assert_eq!(requests(&mut peer), [serde_json::json!(["call", "NerdOpen", ["/d/a.txt", 0], -1])], "the file waited for it");
        });
    }

    #[test]
    fn with_the_socket_off_an_editor_starts_without_the_bootstrap_and_takes_no_later_file() {
        let long = PathBuf::from(format!("/private/tmp/{}.esock", "n".repeat(100)));
        assert!(crate::esock::bind(&long).is_err(), "a path of 104 bytes or more is refused");
        with_app("off", "vim", |app| {
            app.editors.on = false;
            assert_eq!(app.editor_target(), None, "an editor that cannot connect takes no file");
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert!(tried(app, "vim", Path::new("/d/a.txt"), false), "a new pane: {:?}", app.notice);
            assert!(!app.notice.as_deref().unwrap_or_default().contains("--cmd"), "no bootstrap");
            assert!(app.editors.wanted.is_empty(), "nothing waits for an editor that cannot connect");
        });
    }

    #[test]
    fn an_unsupported_setting_starts_nvim_or_vim_instead_and_says_so_once() {
        with_app("fallback", "vim", |app| {
            app.cfg.editor = "hx".into();
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, true);
            let (setting, _) = editor_setting("hx", "", found);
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
            let t = app.tab_mut().unwrap();
            t.panes.get_mut(&2).unwrap().pty = Pty::waiting(2, 80, 24, crate::bell::new().0);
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
    fn a_new_pane_is_opened_when_no_editor_takes_the_file_and_beside_another_account_nothing_starts() {
        with_app("new", "vim", |app| {
            app.run_action(Action::TreeEditNew, &MenuCtx::Tree(PathBuf::from("/d/a.txt")));
            assert!(tried(app, "vim", Path::new("/d/a.txt"), true), "{:?}", app.notice);
            app.open_in_editor(PathBuf::from("/d/a\x15b"), None, false);
            assert_eq!(app.notice.as_deref(), Some(CONTROL_NAME));
            assert!(app.editors.wanted.is_empty());
            app.tab_mut().unwrap().panes.get_mut(&1).unwrap().isolation.files = crate::policy::Files::Account("someone".into());
            let next = app.next_id;
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, true);
            assert_eq!(app.notice.as_deref(), Some("Open in editor: not beside another account's pane"));
            assert_eq!(app.next_id, next, "no pane tried");
        });
        with_app("other", "hx", |app| {
            assert_eq!(app.editor_target(), None, "an editor pane an older build started with helix");
            app.open_in_editor(PathBuf::from("/d/a.txt"), None, false);
            assert!(tried(app, "vim", Path::new("/d/a.txt"), true), "{:?}", app.notice);
        });
    }

    #[test]
    fn an_editor_pane_closes_with_its_editor_and_gets_no_shell_back() {
        with_app("reshell", "hx", |app| {
            app.tab_mut().unwrap().panes.get_mut(&2).unwrap().argv = editor_argv("/usr/local/bin/nu", "hx", None, "/x", false);
            app.drop_pane(2, Some("exit 0"));
            assert!(!log().contains("pane 2: the shell would not start"), "{}", log());
            assert!(log().contains("pane 2 closed: its process left (exit 0)"), "{}", log());
            assert_eq!(app.tab().unwrap().panes.len(), 1);
            app.tab_mut().unwrap().panes.get_mut(&1).unwrap().argv = vec!["claude".into()];
            app.drop_pane(1, Some("exit 0"));
            assert!(log().contains("pane 1: the shell would not start"), "{}", log());
        });
    }

    #[test]
    fn the_tree_menu_offers_a_new_editor_pane_only_beside_an_editor_nerd_sends_files_to() {
        let labels = |app: &App, path: &Path| match app.tree_menu(path.to_path_buf(), false, (1, 1)) {
            Overlay::Menu(m, _) => m.items.iter().take(3).map(|i| i.label.clone()).collect::<Vec<_>>(),
            _ => panic!("a menu"),
        };
        for (setting, offered) in [("vim", true), ("nvim", true), ("hx", false)] {
            with_app(&format!("menu-{setting}"), setting, |app| {
                let file = PathBuf::from("/private/tmp/a.txt");
                let want: &[&str] = if offered { &["Open in editor", "Open in new editor pane", "Open in its app"] } else { &["Open in editor", "Open in its app", "Insert path into pane"] };
                assert_eq!(labels(app, &file), want, "{setting}");
                if offered {
                    app.screen = Rect::new(0, 0, 120, 40);
                    app.overlay = app.tree_menu(file, false, (1, 1));
                    let Overlay::Menu(m, _) = &app.overlay else { panic!("a menu") };
                    let r = m.rect(app.screen);
                    assert!(m.items[1].key.is_empty(), "no key of its own");
                    assert_eq!(app.pointer_at(app.screen, r.x + 2, r.y + 2), crate::pointer::POINTER, "the item shows the hand");
                }
            });
        }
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

    /// A real editor on a terminal of its own, its output drained; keys go in through `keys`.
    struct Ed {
        keys: Box<dyn Write + Send>,
        pid: i32,
        master: Box<dyn portable_pty::MasterPty + Send>,
        child: Box<dyn portable_pty::Child + Send + Sync>,
        _out: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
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
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(1..) = reader.read(&mut b) {}
        });
        let keys = pair.master.take_writer().unwrap();
        Ed { keys, pid, master: pair.master, child, _out: None }
    }

    /// Pane 2 of `app`, alone in a tab: `name` started as nerd starts it, on `file` in `dir`.
    fn real_pane(app: &mut App, name: &str, exe: &Path, dir: &Path, file: &str, channel: bool, leaves: &mut Leaves) -> Ed {
        use std::os::fd::FromRawFd;
        let argv = editor_argv("/bin/zsh", name, None, file, channel);
        let m = marker(&argv).unwrap();
        let mut ed = spawn(exe, &argv[m + 2..], dir, Some(&dir.join("e.sock")), leaves);
        // SAFETY: a fresh copy of the master's descriptor, owned by the File.
        let master = unsafe { std::fs::File::from_raw_fd(nix::libc::dup(ed.master.as_raw_fd().unwrap())) };
        let (mut pty, out) = Pty::fake(2, master);
        pty.child_pid = Some(ed.pid as u32);
        ed._out = Some(out);
        let pane = Pane::new(2, Term::new(120, 30, 100), pty, dir.to_path_buf(), argv);
        let tab = Tab { name: None, layout: Layout::new(2), panes: HashMap::from([(2, pane)]), isolation_new: None };
        app.spaces.push(Space { name: None, cwd: dir.to_path_buf(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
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
            let mut app = App::new(Config::default());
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
            let mut app = App::new(Config::default());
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
            let mut old = App::new(Config::default());
            old.listen_editors(crate::esock::bind(&dir.join("e.sock")).unwrap());
            let mut ed = real_pane(&mut old, name, &exe, &dir, "notes.txt", true, &mut leaves);
            open_and_wait(&mut old, &dir.join("before.txt"));
            let panes = old.handover_panes().unwrap();
            let ph = panes.iter().find(|p| p.id == 2).unwrap().clone();
            assert!(ph.channel.is_some() && ph.channel_next == 2, "{name}: {ph:?}");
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
                listener_fd: -1,
                client: None,
                caps: Default::default(),
                clients: Vec::new(),
                next_id: 3,
                from: String::new(),
            };
            let mut new = App::new(Config::default());
            assert!(new.adopt(&h));
            assert_eq!(new.editors.channels.get(&2).map(|c| c.next()), Some(2), "{name}: ids go on");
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
            app.drop_pane(1, None);
            assert_eq!(app.spaces[0].tabs[0].layout.pane_ids(), [2], "the tab editor is the space's last pane");
            let (ed, _peer) = socket_pane(7, editor_argv(&user_shell(), "vim", None, "/x", true));
            app.spaces[0].files.editors.add(ed);
            app.editors.started.insert(2, Instant::now());
            app.drop_pane(2, Some("code 127"));
            let notice = app.notice.clone().unwrap_or_default();
            assert!(notice.starts_with("the editor vim did not start (exit 127)"), "{notice}");
            assert!(app.pane(7).is_some() && app.spaces.len() == 1, "and the space stays for its block editor: {notice}");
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
            let mut old = App::new(Config::default());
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
            let (ours, _editor) = UnixStream::pair().unwrap();
            old.editors.channels.insert(2, Channel::open(ours, Wire::Json, 5, 2, old.editors.tx.clone(), old.bell.clone()).unwrap());
            let panes = old.handover_panes().unwrap();
            let ph = panes.iter().find(|p| p.id == 2).expect("the block editor is handed over").clone();
            assert!(ph.channel.is_some() && ph.channel_next == 5, "{ph:?}");
            let snapshot = old.snapshot();
            assert_eq!(snapshot.spaces[0].files.panes.len(), 2);
            // What exec does to this build: nothing of it closes the descriptors handed over.
            old.editors.channels.clear();
            std::mem::forget(old);
            let h = crate::session::Handover {
                snapshot: serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap(),
                panes,
                broker_fd: -1,
                broker_pid: 0,
                broker_protocol: 0,
                listener_fd: -1,
                client: None,
                caps: Default::default(),
                clients: Vec::new(),
                next_id: 4,
                from: String::new(),
            };
            let mut new = App::new(Config::default());
            assert!(new.adopt(&h));
            let e = &new.spaces[0].files.editors;
            assert_eq!(e.panes.keys().copied().collect::<Vec<_>>(), [2], "the editor came back, the shell did not");
            assert_eq!(e.layout.as_ref().map(|l| (l.pane_ids(), l.focused())), Some((vec![2], 2)));
            assert_eq!(e.opened.get(&2).map(|s| s.iter().cloned().collect::<Vec<_>>()), Some(vec![PathBuf::from("/x"), PathBuf::from("/y")]), "what it opened came along");
            assert_eq!(new.editors.channels.get(&2).map(|c| c.next()), Some(5), "its channel and next id came with it");
            assert!(new.pane(1).is_some() && new.pane(3).is_none());
            assert!(new.all_panes().filter(|p| new.locate(p.id) == Some(Place::Files(0))).all(|p| started_editor(&p.argv)), "no shell in the block");
            let again = new.handover_panes().unwrap();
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
}
