//! Open in editor: a file from the tree goes into an editor pane nerd started, or into a new one.

use super::*;
use super::commands::CONTROL_NAME;

/// Marks a pane nerd started as an editor; `editor_kind` reads it back from the pane's argv, which outlives an Update.
const MARKER: &str = "nerd-editor";
const SH: &str = "exec \"$@\"";
// ceiling: fish's form is unverified (no fish on the Mac it was written on); the way past is a live check under fish.
const FISH: &str = "exec $argv[2..-1]";
/// vim's open command waits this long after the keys that reach normal mode.
const PAUSE: Duration = Duration::from_millis(50);
/// helix reads Escape and `:` arriving in one read as Option + colon: its open command waits until the pane printed
/// nothing for `QUIET` after the Escape (whose own redraw does not count), and is dropped for a new pane after `SETTLE`.
// ceiling: a helix busy without printing for half a second (a folder of thousands of entries) still reads both writes at once; the way past is a remote API.
const QUIET: Duration = Duration::from_millis(100);
const SETTLE: Duration = Duration::from_secs(1);
/// helix stays busy for seconds after an open: nerd types into it again only after this, and only once it printed nothing for `PRINTED`.
const TYPED: Duration = Duration::from_secs(3);
const PRINTED: Duration = Duration::from_millis(500);
/// An editor pane that leaves with an error this soon did not start: its editor is missing, or refused its arguments.
const START: Duration = Duration::from_secs(2);
const ACCOUNT: &str = "Open in editor: not beside another account's pane";

/// What nerd knows of an editor it started: vi, vim and nvim, and helix, take a file while open; any other does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditorKind {
    Vim,
    Helix,
    Other,
}

impl EditorKind {
    /// The executables nerd types into for this kind: whatever else runs in front (a program the shell's startup
    /// files `exec`, or one the editor started) gets nothing.
    fn programs(self) -> &'static [&'static str] {
        match self {
            EditorKind::Vim => &["vi", "vim", "nvim"],
            EditorKind::Helix => &["hx", "helix"],
            EditorKind::Other => &[],
        }
    }
}

/// The open command's second write, sent from the tick once the editor had `PAUSE` to read the first.
pub(super) struct PendingOpen {
    pane: PaneId,
    at: Instant,
    bytes: Vec<u8>,
    path: String,
    line: Option<u32>,
}

fn base(word: &str) -> &str {
    std::path::Path::new(word).file_name().and_then(|n| n.to_str()).unwrap_or(word)
}

fn kind_of(word: Option<&str>) -> EditorKind {
    match word.map(base) {
        Some("vi" | "vim" | "nvim") => EditorKind::Vim,
        Some("hx" | "helix") => EditorKind::Helix,
        _ => EditorKind::Other,
    }
}

/// The editor pane's argv: the user's login shell execs the editor, the path an argument and never shell text.
// ceiling: the setting is split on whitespace, so one argument cannot hold a space; the way past is a list form of the key.
pub(super) fn editor_argv(shell: &str, setting: &str, line: Option<u32>, path: &str) -> Vec<String> {
    let words: Vec<String> = setting.split_whitespace().map(String::from).collect();
    let tail = match line {
        Some(n) if kind_of(words.first().map(String::as_str)) == EditorKind::Helix => vec![format!("{path}:{n}")],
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

/// The kind of editor a pane's argv starts; None for a pane `editor_argv` did not build.
pub(super) fn editor_kind(argv: &[String]) -> Option<EditorKind> {
    marker(argv).map(|m| kind_of(argv.get(m + 1).map(String::as_str)))
}

/// What nerd types to open `path` in a running editor: a write that reaches normal mode, then the open command.
/// None when that editor has no command for it, or the path holds what helix would read as more than a name.
// ceiling: typed keys cancel what was half typed and fail where `:` or the mode keys are remapped; the way past is nvim's remote API.
pub(super) fn editor_keys(kind: EditorKind, path: &str, line: Option<u32>) -> Option<(Vec<u8>, Vec<u8>)> {
    match kind {
        EditorKind::Vim => {
            let mut cmd = String::from(":tabedit ");
            if let Some(n) = line {
                cmd.push_str(&format!("+{n} "));
            }
            // vim's fnameescape set: unescaped, these expand (backticks run a command) or end the command.
            for c in path.chars() {
                if " \t*?[{`$\\%#'\"|!<".contains(c) {
                    cmd.push('\\');
                }
                cmd.push(c);
            }
            cmd.push('\r');
            Some((vec![0x1C, 0x0E], cmd.into_bytes()))
        }
        EditorKind::Helix => {
            if path.contains(['\\', '%', '\'', '"', '`']) {
                return None;
            }
            let mut cmd = format!(":open {}", path.replace(' ', "\\ "));
            if let Some(n) = line {
                cmd.push_str(&format!(":{n}"));
            }
            cmd.push('\r');
            Some((vec![0x1B], cmd.into_bytes()))
        }
        EditorKind::Other => None,
    }
}

impl App {
    /// Open in editor: into the tab's editor that takes files, unless `new`, else in a new editor pane right of the active one.
    pub(super) fn open_in_editor(&mut self, path: PathBuf, line: Option<u32>, new: bool) {
        self.focus = Focus::Panes;
        self.tree_zoom = false;
        let path = std::path::absolute(&path).unwrap_or(path).to_string_lossy().into_owned();
        if path.chars().any(char::is_control) {
            self.notice = Some(CONTROL_NAME.into());
            return;
        }
        if (!new && self.type_open(&path, line)) || self.editor_pane(&path, line) {
            self.plugins.emit(crate::plugins::Event::FileChosen { path: path.into() });
        }
    }

    /// The focused pane when it is an editor that takes files, else the newest such pane in the tab.
    pub(super) fn editor_target(&self) -> Option<PaneId> {
        let t = self.tab()?;
        let takes = |id: &PaneId| t.panes.get(id).and_then(|p| editor_kind(&p.argv)).is_some_and(|k| k != EditorKind::Other);
        let focused = t.layout.focused();
        if takes(&focused) {
            return Some(focused);
        }
        t.panes.keys().copied().filter(takes).max()
    }

    /// The first write into the tab's editor; false when there is none that takes the file now.
    fn type_open(&mut self, path: &str, line: Option<u32>) -> bool {
        if self.pending_open.is_some() {
            return false;
        }
        let Some(id) = self.editor_target() else { return false };
        let typed = self.editor_typed.get(&id).is_some_and(|t| t.elapsed() < TYPED);
        let Some(p) = self.pane_mut(id) else { return false };
        let Some(kind) = editor_kind(&p.argv) else { return false };
        let Some((first, bytes)) = editor_keys(kind, path, line) else { return false };
        if kind == EditorKind::Helix && (typed || p.term.last_output().elapsed() < PRINTED) {
            return false;
        }
        if !p.pty.may_type(kind.programs()) {
            return false;
        }
        p.pty.write(&first);
        let now = Instant::now();
        self.pending_open = Some(PendingOpen { pane: id, at: now, bytes, path: path.to_string(), line });
        self.editor_typed.insert(id, now);
        self.focus_pane(id);
        self.dirty = true;
        true
    }

    /// A new pane right of the active one, its editor on `path`; false when none started.
    fn editor_pane(&mut self, path: &str, line: Option<u32>) -> bool {
        let Some(t) = self.tab() else { return false };
        let from = t.layout.focused();
        let Some(cwd) = t.panes.get(&from).map(|p| p.cwd.clone()) else { return false };
        let iso = self.isolation_for_new(self.active, self.spaces.get(self.active).map(|sp| sp.active_tab), Some(from));
        // The account's wrapper runs that account's login shell instead of this argv: a shell nerd would type into.
        if matches!(iso.files, crate::policy::Files::Account(_)) {
            self.notice = Some(ACCOUNT.into());
            return false;
        }
        let setting = [self.cfg.editor.clone(), std::env::var("EDITOR").unwrap_or_default()].into_iter().find(|s| !s.trim().is_empty()).unwrap_or_else(|| "vi".into());
        let argv = editor_argv(&user_shell(), &setting, line, path);
        let Some(pane) = self.spawn_pane(cwd, argv, iso) else { return false };
        let id = pane.id;
        let Some(t) = self.tab_mut() else { return false };
        t.layout.split(Dir::Horizontal, id);
        t.panes.insert(id, pane);
        self.editor_started.insert(id, Instant::now());
        self.dirty = true;
        crate::log::info("file opened in a new editor pane");
        true
    }

    /// The open command's second write; a pane that went, no longer passes `may_type`, or a helix that did not go
    /// quiet within `SETTLE`, gets a new editor pane instead.
    pub fn tick_editor(&mut self) -> bool {
        let Some(o) = self.pending_open.as_ref() else { return false };
        // Quiet since the later of the Escape and the pane's last output.
        let quiet = |pane: &Pane| pane.term.last_output().max(o.at).elapsed() >= QUIET;
        // A key or paste of the person's since the first write would land in the command line, or be the command.
        let keyed = self.mail.owner_typed.get(&o.pane).is_some_and(|t| *t >= o.at);
        let helix = self.pane(o.pane).filter(|p| editor_kind(&p.argv) == Some(EditorKind::Helix));
        let due = keyed
            || match helix {
                Some(p) => quiet(p) || o.at.elapsed() >= SETTLE,
                None => o.at.elapsed() >= PAUSE,
            };
        if !due {
            return false;
        }
        let Some(o) = self.pending_open.take() else { return false };
        let ready = |pane: &Pane| match editor_kind(&pane.argv) {
            _ if keyed => false,
            Some(EditorKind::Helix) if pane.term.last_output().max(o.at).elapsed() < QUIET => false,
            Some(k) => pane.pty.may_type(k.programs()),
            None => false,
        };
        match self.pane_mut(o.pane) {
            Some(pane) if ready(pane) => {
                pane.pty.write(&o.bytes);
                self.editor_typed.insert(o.pane, Instant::now());
                crate::log::info("file opened in the editor pane");
            }
            _ => {
                self.editor_pane(&o.path, o.line);
            }
        }
        true
    }

    /// An editor pane nerd started that leaves with an error within `START` did not start: a notice says so.
    pub(super) fn editor_left(&mut self, id: PaneId, how: &str) {
        let Some(at) = self.editor_started.remove(&id) else { return };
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
    use crate::pty::type_tests::{named, settle, stop, terminal};
    use std::path::Path;

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_argv_runs_the_editor_through_the_login_shell_with_the_path_as_an_argument() {
        assert_eq!(editor_argv("/bin/zsh", "nvim", Some(3), "/a b/c"), words(&["/bin/zsh", "-l", "-i", "-c", "exec \"$@\"", "nerd-editor", "nvim", "+3", "/a b/c"]));
        for sh in ["/bin/bash", "/bin/sh", "/bin/ksh", "/bin/dash", "/opt/homebrew/bin/bash"] {
            assert_eq!(editor_argv(sh, "vim", None, "/x")[..6], words(&[sh, "-l", "-i", "-c", "exec \"$@\"", "nerd-editor"]), "{sh}");
        }
        assert_eq!(editor_argv("/opt/homebrew/bin/fish", "hx", Some(7), "/x"), words(&["/opt/homebrew/bin/fish", "-l", "-i", "-c", "exec $argv[2..-1]", "nerd-editor", "hx", "/x:7"]));
        assert_eq!(editor_argv("/usr/local/bin/nu", "nvim -u NONE", None, "/x"), words(&["/bin/sh", "-c", "exec \"$@\"", "nerd-editor", "nvim", "-u", "NONE", "/x"]), "any other shell: /bin/sh");
        assert_eq!(editor_argv("/bin/zsh", "  nano  ", Some(2), "/x")[6..], words(&["nano", "+2", "/x"]));
        assert_eq!(editor_argv("/bin/zsh", "/opt/homebrew/bin/hx", Some(2), "/x")[6..], words(&["/opt/homebrew/bin/hx", "/x:2"]), "helix takes the line after the path");
    }

    #[test]
    fn the_kind_comes_back_from_the_argv_and_only_from_the_markers_place() {
        let cases = [("vi", EditorKind::Vim), ("vim", EditorKind::Vim), ("/usr/bin/vim", EditorKind::Vim), ("nvim -u NONE", EditorKind::Vim), ("hx", EditorKind::Helix), ("helix", EditorKind::Helix), ("nano", EditorKind::Other), ("code -w", EditorKind::Other), ("nerd-editor", EditorKind::Other)];
        for shell in ["/bin/zsh", "/opt/homebrew/bin/fish", "/usr/local/bin/nu"] {
            for (setting, kind) in cases {
                assert_eq!(editor_kind(&editor_argv(shell, setting, Some(1), "/p")), Some(kind), "{shell} {setting}");
            }
        }
        assert_eq!(editor_kind(&shell_argv()), None, "a shell pane");
        assert_eq!(editor_kind(&words(&["vim", "nerd-editor", "x"])), None);
        assert_eq!(editor_kind(&words(&["/bin/zsh", "-l", "-i", "-c", "vim", "nerd-editor", "vim"])), None, "another script before the marker");
        assert_eq!(editor_kind(&words(&["/bin/zsh", "-l", "-i", "-c", "exec \"$@\"", "x", "nerd-editor", "vim"])), None, "the marker elsewhere");
        assert_eq!(editor_kind(&[]), None);
    }

    #[test]
    fn the_keys_reach_normal_mode_then_open_the_name_as_written() {
        let (first, second) = editor_keys(EditorKind::Vim, "/d/a b%#|`$*'\"\\[{?!<;\t.txt", Some(4)).unwrap();
        assert_eq!(first, b"\x1c\x0e");
        assert_eq!(String::from_utf8(second).unwrap(), ":tabedit +4 /d/a\\ b\\%\\#\\|\\`\\$\\*\\'\\\"\\\\\\[\\{\\?\\!\\<;\\\t.txt\r");
        assert_eq!(editor_keys(EditorKind::Vim, "/d/x", None).unwrap().1, b":tabedit /d/x\r");
        let (first, second) = editor_keys(EditorKind::Helix, "/d/a b$(x)|#;.txt", Some(9)).unwrap();
        assert_eq!(first, b"\x1b");
        assert_eq!(String::from_utf8(second).unwrap(), ":open /d/a\\ b$(x)|#;.txt:9\r");
        assert_eq!(editor_keys(EditorKind::Helix, "/d/x", None).unwrap().1, b":open /d/x\r");
        for bad in ["/d/a%b", "/d/a\\b", "/d/a'b", "/d/a\"b", "/d/a`b"] {
            assert_eq!(editor_keys(EditorKind::Helix, bad, None), None, "{bad}: a new pane, nothing typed");
        }
        assert_eq!(editor_keys(EditorKind::Other, "/d/x", Some(1)), None);
    }

    fn program(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
        path.into_iter().chain([PathBuf::from("/usr/bin"), PathBuf::from("/opt/homebrew/bin")]).map(|d| d.join(name)).find(|p| p.is_file())
    }

    /// The real editor passes `may_type`, helix with a language server in its group, and gets the typed keys for
    /// hostile names: nothing runs, and `:w` writes each file under its own name.
    fn real(name: &str, args: &[&str], kind: EditorKind) {
        use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;
        let Some(exe) = program(name) else { return };
        // helix lists completions at every typed character of the path: in a temp folder of thousands of entries that takes minutes.
        let mut template = *b"/private/tmp/nerd-editor-XXXXXX\0";
        // SAFETY: a NUL-terminated template that mkdtemp rewrites in place.
        assert!(!unsafe { nix::libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null(), "a folder of its own");
        let dir = PathBuf::from(String::from_utf8_lossy(&template[..template.len() - 1]).into_owned());
        let mut leaves = Leaves(dir.clone(), None);
        if kind == EditorKind::Helix {
            // A language server that never answers, started in hx's own group as rust-analyzer is.
            std::fs::create_dir_all(dir.join(".config/helix")).unwrap();
            let lsp = "[language-server.mute]\ncommand = \"/bin/sleep\"\nargs = [\"120\"]\n\n[[language]]\nname = \"rust\"\nlanguage-servers = [\"mute\"]\n";
            std::fs::write(dir.join(".config/helix/languages.toml"), lsp).unwrap();
        }
        let hit = dir.join("hit");
        let names = ["`touch hit`", "$(touch hit)", "a%b", "a#b", "a|!touch hit", "a;touch hit", "sp ace", "q'u\"o", "back\\slash", "st*r", "br[ac]e{t}", "$HOME", "ex!cl", "<cfile>"];
        let pair = NativePtySystem::default().openpty(PtySize { rows: 30, cols: 250, pixel_width: 0, pixel_height: 0 }).unwrap();
        let mut cmd = CommandBuilder::new(&exe);
        cmd.args(args);
        cmd.cwd(&dir);
        cmd.env("HOME", &dir);
        cmd.env("TERM", "xterm-256color");
        let mut child = pair.slave.spawn_command(cmd).unwrap();
        let pid = child.process_id().unwrap() as i32;
        leaves.1 = Some(pid);
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shown = seen.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(1..) = reader.read(&mut b) {
                shown.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let mut w = pair.master.take_writer().unwrap();
        let pause = |ms: u64| std::thread::sleep(Duration::from_millis(ms));
        for _ in 0..100 {
            if seen.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            pause(100);
        }
        // The pause is the one thing not under test here: helix busy drawing completions reads both writes at once.
        let quiet = if kind == EditorKind::Helix { 1000 } else { 150 };
        pause(quiet);
        if kind == EditorKind::Helix {
            let until = Instant::now() + Duration::from_secs(10);
            while crate::pty::type_tests::members(pid) < 2 && Instant::now() < until {
                pause(20);
            }
            assert!(crate::pty::type_tests::members(pid) >= 2, "hx started its language server in its group");
        }
        // SAFETY: a fresh copy of the master's descriptor, owned by the File.
        let master = unsafe { std::fs::File::from_raw_fd(nix::libc::dup(pair.master.as_raw_fd().unwrap())) };
        let (mut pty, _out) = Pty::fake(1, master);
        pty.child_pid = Some(pid as u32);
        let other = if kind == EditorKind::Vim { EditorKind::Helix } else { EditorKind::Vim };
        assert!(pty.may_type(kind.programs()) && !pty.may_type(other.programs()), "{name}: in front, raw, alone with its terminal");
        let mut opened = Vec::new();
        for n in names {
            let path = dir.join(n).to_string_lossy().into_owned();
            let Some((first, second)) = editor_keys(kind, &path, None) else { continue };
            w.write_all(&first).unwrap();
            pause(quiet);
            w.write_all(&second).unwrap();
            pause(150);
            w.write_all(b":w\r").unwrap();
            let until = Instant::now() + Duration::from_secs(20);
            while !Path::new(&path).exists() && Instant::now() < until {
                pause(20);
            }
            pause(quiet);
            opened.push(path);
        }
        w.write_all(b"\x1b").unwrap();
        pause(quiet);
        w.write_all(b":qa!\r").unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
        let _ = child.wait();
        assert!(!hit.exists(), "{name}: a name typed into it ran a command");
        let missing: Vec<&String> = opened.iter().filter(|p| !Path::new(p).exists()).collect();
        assert!(missing.is_empty(), "{name}: not written under its own name: {missing:?}");
        assert!(opened.len() >= 5, "{name}: only {} names typed", opened.len());
    }

    /// Removes its folder and kills its process group when dropped, so a failing run leaves nothing.
    struct Leaves(PathBuf, Option<i32>);

    impl Drop for Leaves {
        fn drop(&mut self) {
            if let Some(pid) = self.1 {
                let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_hostile_name_typed_into_vim_runs_nothing_and_opens_that_file() {
        real("vim", &["-u", "NONE", "-i", "NONE", "-N", "-n"], EditorKind::Vim);
    }

    #[test]
    fn a_hostile_name_typed_into_nvim_runs_nothing_and_opens_that_file() {
        real("nvim", &["--clean", "-n"], EditorKind::Vim);
    }

    #[test]
    fn a_hostile_name_typed_into_helix_runs_nothing_and_opens_that_file() {
        real("hx", &["main.rs"], EditorKind::Helix);
    }

    fn read_until(path: &Path, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        for _ in 0..200 {
            if done(&std::fs::read(path).unwrap_or_default()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::read(path).unwrap_or_default()
    }

    /// Pane 1 a shell, focused; pane 2 an editor nerd started with `setting`, its terminal real, raw or cooked, with
    /// a program named as the setting's editor in front and what is typed into it in `typed`. The editor setting is
    /// `vim`. No broker: a new pane is tried and refused.
    fn with_editor(tag: &str, setting: &str, raw: bool, f: impl FnOnce(&mut App, &Path, &Path)) {
        with_front(tag, setting, base(setting.split_whitespace().next().unwrap()), raw, f);
    }

    /// As `with_editor`, with the program in front named `front`.
    fn with_front(tag: &str, setting: &str, name: &str, raw: bool, f: impl FnOnce(&mut App, &Path, &Path)) {
        crate::session::tests::with_temp_state_dir(&format!("editor-{tag}"), || {
            let dir = crate::paths::test_dir(&format!("editor-{tag}")).canonicalize().unwrap();
            let typed = dir.join("typed");
            let (master, front) = terminal(raw, "", &named(&dir, name), Some(&typed));
            settle(&front, 1, name);
            let mut app = App::new(Config::default());
            app.cfg.editor = "vim".into();
            let null = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
            let (shell, _shell_out) = Pty::fake(1, null);
            let (mut pty, _editor_out) = Pty::fake(2, master);
            pty.child_pid = Some(front.id());
            let one = Pane::new(1, Term::new(80, 24, 100), shell, dir.clone(), shell_argv());
            let two = Pane::new(2, Term::new(80, 24, 100), pty, dir.clone(), editor_argv(&user_shell(), setting, None, "/x"));
            let mut layout = Layout::new(1);
            layout.split(Dir::Horizontal, 2);
            layout.focus(1);
            let tab = Tab { name: None, layout, panes: HashMap::from([(1, one), (2, two)]), isolation_new: None };
            app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: vec![tab], active_tab: 0, isolation_new: None });
            app.next_id = 3;
            f(&mut app, &dir, &typed);
            drop(app);
            stop(front);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The notice of a new editor pane tried for `path`: no broker in a unit test.
    fn tried(app: &App, path: &Path, line: Option<u32>) -> bool {
        let argv = editor_argv(&user_shell(), "vim", line, &path.to_string_lossy()).join(" ");
        app.notice.as_deref().is_some_and(|n| n.starts_with(&format!("failed to launch {argv}: ")))
    }

    fn log() -> String {
        std::fs::read_to_string(crate::session::state_dir().join("daemon.log")).unwrap_or_default()
    }

    #[test]
    fn the_file_goes_into_the_tabs_editor_in_two_writes_and_a_second_open_meanwhile_gets_a_new_pane() {
        with_editor("typed", "vim", true, |app, dir, typed| {
            app.tree_zoom = true;
            app.focus = Focus::Tree;
            app.open_in_editor(dir.join("a b.txt"), Some(3), false);
            assert_eq!(read_until(typed, |s| s.len() >= 2), b"\x1c\x0e", "the first write alone");
            assert!(app.notice.is_none(), "{:?}", app.notice);
            assert_eq!((app.tree_zoom, app.focus, app.tab().unwrap().layout.focused()), (false, Focus::Panes, 2), "the editor has the keys, the tree's full screen is left");
            assert!(!app.tick_editor(), "not before the pause");
            app.open_in_editor(dir.join("c.txt"), None, false);
            assert!(tried(app, &dir.join("c.txt"), None), "{:?}", app.notice);
            std::thread::sleep(PAUSE + Duration::from_millis(10));
            assert!(app.tick_editor());
            let want = format!("\x1c\x0e:tabedit +3 {}/a\\ b.txt\r", dir.display());
            assert_eq!(String::from_utf8(read_until(typed, |s| s.len() >= want.len())).unwrap(), want);
            assert!(!app.tick_editor(), "sent once");
            assert!(log().contains("file opened in the editor pane"), "{}", log());
            assert!(!log().contains("a b.txt"), "no path in the log");
        });
    }

    #[test]
    fn a_waiting_write_whose_editor_went_or_stopped_reading_raw_keys_opens_a_new_pane() {
        for gone in [true, false] {
            with_editor(&format!("pending-{gone}"), "nvim", true, |app, dir, typed| {
                app.open_in_editor(dir.join("a.txt"), None, false);
                assert_eq!(read_until(typed, |s| !s.is_empty()), b"\x1c\x0e");
                let t = app.tab_mut().unwrap();
                if gone {
                    t.layout.close(2);
                    t.panes.remove(&2);
                } else {
                    t.panes.get_mut(&2).unwrap().pty.child_pid = None;
                }
                std::thread::sleep(PAUSE + Duration::from_millis(10));
                assert!(app.tick_editor());
                assert!(tried(app, &dir.join("a.txt"), None), "gone {gone}: {:?}", app.notice);
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!(std::fs::read(typed).unwrap_or_default(), b"\x1c\x0e", "gone {gone}: no second write");
            });
        }
    }

    #[test]
    fn a_new_pane_is_opened_when_no_editor_takes_the_file_now_and_nothing_is_typed() {
        // nano has no open command; a cooked terminal is not a program reading raw keys; helix gets no quote; any other
        // raw program in front of an editor pane (one the shell's startup files exec, say) is not the editor.
        let cases = [("nano", "nano", "nano", true, "a.txt"), ("cooked", "vim", "vim", false, "a.txt"), ("quote", "hx", "hx", true, "it's.txt"), ("sleep-vim", "vim", "sleep", true, "a.txt"), ("sleep-hx", "hx", "sleep", true, "a.txt")];
        for (tag, setting, front, raw, name) in cases {
            with_front(tag, setting, front, raw, |app, dir, typed| {
                assert_eq!(app.editor_target().is_some(), setting != "nano", "{tag}");
                app.open_in_editor(dir.join(name), Some(5), false);
                assert!(tried(app, &dir.join(name), Some(5)), "{tag}: {:?}", app.notice);
                assert!(app.pending_open.is_none());
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!(std::fs::read(typed).unwrap_or_default(), b"", "{tag}: nothing typed");
            });
        }
        with_editor("new", "vim", true, |app, dir, typed| {
            app.run_action(Action::TreeEditNew, &MenuCtx::Tree(dir.join("a.txt")));
            assert!(tried(app, &dir.join("a.txt"), None), "{:?}", app.notice);
            app.open_in_editor(dir.join("a\x15b"), None, false);
            assert_eq!(app.notice.as_deref(), Some(CONTROL_NAME));
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(std::fs::read(typed).unwrap_or_default(), b"", "Open in new editor pane types nothing");
        });
    }

    #[test]
    fn beside_another_accounts_pane_nothing_starts_and_a_notice_says_why() {
        with_editor("account", "nano", true, |app, dir, typed| {
            app.tab_mut().unwrap().panes.get_mut(&1).unwrap().isolation.files = crate::policy::Files::Account("someone".into());
            app.open_in_editor(dir.join("a.txt"), None, false);
            assert_eq!(app.notice.as_deref(), Some("Open in editor: not beside another account's pane"));
            assert_eq!(app.next_id, 3, "no pane tried");
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(std::fs::read(typed).unwrap_or_default(), b"");
        });
    }

    #[test]
    fn an_editor_pane_closes_with_its_editor_and_gets_no_shell_back() {
        with_editor("reshell", "vim", true, |app, _, _| {
            // the form for a shell nerd has no login form for: argv[0] is not the user's shell
            app.tab_mut().unwrap().panes.get_mut(&2).unwrap().argv = editor_argv("/usr/local/bin/nu", "vim", None, "/x");
            app.drop_pane(2, Some("exit 0"));
            assert!(!log().contains("pane 2: the shell would not start"), "{}", log());
            assert!(log().contains("pane 2 closed: its process left (exit 0)"), "{}", log());
            assert_eq!(app.tab().unwrap().panes.len(), 1);
            // a command pane, for contrast, is given a shell, which fails here with no broker
            app.tab_mut().unwrap().panes.get_mut(&1).unwrap().argv = vec!["claude".into()];
            app.drop_pane(1, Some("exit 0"));
            assert!(log().contains("pane 1: the shell would not start"), "{}", log());
        });
    }

    #[test]
    fn the_tree_menu_offers_a_new_editor_pane_only_beside_an_editor_that_takes_files() {
        let labels = |app: &App, path: &Path| match app.tree_menu(path.to_path_buf(), false, (1, 1)) {
            Overlay::Menu(m, _) => m.items.iter().take(3).map(|i| i.label.clone()).collect::<Vec<_>>(),
            _ => panic!("a menu"),
        };
        for (setting, offered) in [("vim", true), ("hx", true), ("nano", false)] {
            with_editor(&format!("menu-{setting}"), setting, true, |app, dir, _| {
                let file = dir.join("a.txt");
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

    fn ago(d: Duration) -> Instant {
        Instant::now().checked_sub(d).unwrap()
    }

    #[test]
    fn an_editor_pane_that_leaves_with_an_error_at_once_says_its_editor_did_not_start() {
        with_editor("left", "nvim -u NONE", true, |app, _, _| {
            app.editor_started.insert(2, Instant::now());
            app.drop_pane(2, Some("code 127"));
            assert_eq!(app.notice.as_deref(), Some("the editor nvim did not start (exit 127)"));
            assert!(app.editor_started.is_empty(), "forgotten with its pane");
        });
        with_editor("left-cases", "nvim", true, |app, _, _| {
            let notice = |app: &mut App, id: PaneId, started: Instant, how: &str| {
                app.notice = None;
                app.editor_started.insert(id, started);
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

    #[test]
    fn a_helix_typed_into_or_printing_lately_gets_a_new_pane_and_vim_does_not_mind() {
        // (tag, setting, typed ago, printed ago, typed into)
        let cases = [("hx-typed", "hx", Some(1), None, false), ("hx-printed", "hx", None, Some(100), false), ("hx-quiet", "hx", Some(4), None, true), ("vim-typed", "vim", Some(1), None, true)];
        for (tag, setting, typed_s, printed_ms, typed_into) in cases {
            with_editor(tag, setting, true, |app, dir, typed| {
                if let Some(s) = typed_s {
                    app.editor_typed.insert(2, ago(Duration::from_secs(s)));
                }
                if let Some(ms) = printed_ms {
                    app.pane_mut(2).unwrap().term.feed(b"x");
                    std::thread::sleep(Duration::from_millis(ms));
                }
                app.open_in_editor(dir.join("a.txt"), None, false);
                assert_eq!(app.pending_open.is_some(), typed_into, "{tag}: {:?}", app.notice);
                if typed_into {
                    assert!(!read_until(typed, |s| !s.is_empty()).is_empty(), "{tag}: the first write");
                } else {
                    assert!(tried(app, &dir.join("a.txt"), None), "{tag}: {:?}", app.notice);
                    std::thread::sleep(Duration::from_millis(50));
                    assert_eq!(std::fs::read(typed).unwrap_or_default(), b"", "{tag}: nothing typed");
                }
            });
        }
    }

    #[test]
    fn helix_gets_its_open_command_once_it_went_quiet_after_the_escape_or_a_new_pane_after_a_second() {
        with_editor("hx-redraw", "hx", true, |app, dir, typed| {
            app.open_in_editor(dir.join("a.txt"), None, false);
            assert_eq!(read_until(typed, |s| !s.is_empty()), b"\x1b");
            std::thread::sleep(Duration::from_millis(20));
            // the mode line it redraws for the Escape
            app.pane_mut(2).unwrap().term.feed(b"x");
            assert!(!app.tick_editor(), "not while it prints");
            std::thread::sleep(Duration::from_millis(60));
            assert!(!app.tick_editor(), "not before 100 ms of quiet");
            std::thread::sleep(Duration::from_millis(70));
            assert!(app.tick_editor(), "quiet for 100 ms");
            let want = format!("\x1b:open {}/a.txt\r", dir.display());
            assert_eq!(String::from_utf8(read_until(typed, |s| s.len() >= want.len())).unwrap(), want);
            assert!(app.notice.is_none(), "{:?}", app.notice);
        });
        with_editor("hx-busy", "hx", true, |app, dir, typed| {
            app.open_in_editor(dir.join("a.txt"), None, false);
            assert_eq!(read_until(typed, |s| !s.is_empty()), b"\x1b");
            let start = Instant::now();
            let mut ticked = false;
            while start.elapsed() < SETTLE + Duration::from_millis(100) && !ticked {
                app.pane_mut(2).unwrap().term.feed(b"x");
                std::thread::sleep(Duration::from_millis(30));
                ticked = app.tick_editor();
            }
            assert!(ticked && start.elapsed() >= SETTLE - Duration::from_millis(50), "given up after a second, not before");
            assert!(tried(app, &dir.join("a.txt"), None), "{:?}", app.notice);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(std::fs::read(typed).unwrap_or_default(), b"\x1b", "no second write");
        });
    }

    #[test]
    fn a_key_or_paste_of_the_persons_before_the_second_write_drops_it_for_a_new_pane() {
        for (tag, setting, paste) in [("key-vim", "vim", false), ("paste-vim", "vim", true), ("key-hx", "hx", false)] {
            with_editor(tag, setting, true, |app, dir, typed| {
                app.open_in_editor(dir.join("a.txt"), None, false);
                let first = read_until(typed, |s| !s.is_empty());
                assert_eq!(app.tab().unwrap().layout.focused(), 2, "{tag}: the editor has the keys");
                if paste {
                    app.paste("x");
                } else {
                    app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
                }
                let keyed = read_until(typed, |s| s.len() > first.len());
                assert!(app.tick_editor(), "{tag}: dropped at once");
                assert!(tried(app, &dir.join("a.txt"), None), "{tag}: {:?}", app.notice);
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(std::fs::read(typed).unwrap_or_default(), keyed, "{tag}: no second write after the person's key");
            });
        }
    }

    /// A real helix in insert mode, its output pumped into the pane as the server does: Escape, then the open command
    /// once it went quiet, in the same helix.
    #[test]
    fn a_real_helix_in_insert_mode_takes_the_file_in_the_same_editor() {
        use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;
        let Some(exe) = program("hx") else { return };
        crate::session::tests::with_temp_state_dir("editor-real-insert", || {
            let mut template = *b"/private/tmp/nerd-editor-XXXXXX\0";
            // SAFETY: a NUL-terminated template that mkdtemp rewrites in place.
            assert!(!unsafe { nix::libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null(), "a folder of its own");
            let dir = PathBuf::from(String::from_utf8_lossy(&template[..template.len() - 1]).into_owned());
            let mut leaves = Leaves(dir.clone(), None);
            let pair = NativePtySystem::default().openpty(PtySize { rows: 30, cols: 120, pixel_width: 0, pixel_height: 0 }).unwrap();
            let mut cmd = CommandBuilder::new(&exe);
            cmd.arg("notes.txt");
            cmd.cwd(&dir);
            cmd.env("HOME", &dir);
            cmd.env("TERM", "xterm-256color");
            let child = pair.slave.spawn_command(cmd).unwrap();
            let pid = child.process_id().unwrap() as i32;
            leaves.1 = Some(pid);
            drop(pair.slave);
            // SAFETY: a fresh copy of the master's descriptor, owned by the File.
            let master = unsafe { std::fs::File::from_raw_fd(nix::libc::dup(pair.master.as_raw_fd().unwrap())) };
            let (mut pty, output) = Pty::fake(2, master);
            pty.child_pid = Some(pid as u32);
            let mut reader = pair.master.try_clone_reader().unwrap();
            std::thread::spawn(move || {
                let mut b = [0u8; 4096];
                while let Ok(n @ 1..) = reader.read(&mut b) {
                    if output.send(b[..n].to_vec()).is_err() {
                        break;
                    }
                }
            });
            let mut w = pair.master.take_writer().unwrap();
            let mut app = App::new(Config::default());
            let pane = Pane::new(2, Term::new(120, 30, 100), pty, dir.clone(), editor_argv(&user_shell(), "hx", None, "notes.txt"));
            let tab = Tab { name: None, layout: Layout::new(2), panes: HashMap::from([(2, pane)]), isolation_new: None };
            app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: vec![tab], active_tab: 0, isolation_new: None });
            app.next_id = 3;
            let pump = |app: &mut App, ms: u64| {
                let until = Instant::now() + Duration::from_millis(ms);
                while Instant::now() < until {
                    app.pump_pty(Duration::from_millis(4));
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            pump(&mut app, 1500);
            w.write_all(b"ihello").unwrap();
            pump(&mut app, 1000);
            app.open_in_editor(dir.join("target.txt"), None, false);
            assert!(app.pending_open.is_some(), "typed into: {:?}", app.notice);
            let until = Instant::now() + Duration::from_secs(2);
            while app.pending_open.is_some() && Instant::now() < until {
                app.pump_pty(Duration::from_millis(4));
                app.tick_editor();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(app.pending_open.is_none() && app.notice.is_none(), "sent, no new pane: {:?}", app.notice);
            pump(&mut app, 1000);
            w.write_all(b":w\r").unwrap();
            let target = dir.join("target.txt");
            let until = Instant::now() + Duration::from_secs(10);
            while !target.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(target.exists(), "the same helix opened the file and wrote it");
            assert!(!dir.join("notes.txt").exists(), "the insert-mode text stayed unsaved in its own buffer");
            drop(app);
        });
    }
}
