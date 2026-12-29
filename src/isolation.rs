//! Pane isolation: the wrapper that starts a pane in its folder or account, and its network proxy.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction, signal};

use crate::layout::PaneId;
use crate::plugins::{canon, quote};
use crate::policy::{Files, Isolation, Network};

impl crate::app::App {
    /// The pane split from, else the tab's default, else the space's: a split of an isolated pane never opens a hole.
    pub(crate) fn isolation_for_new(&self, si: usize, ti: Option<usize>, from: Option<PaneId>) -> Isolation {
        let sp = self.spaces.get(si);
        from.and_then(|id| self.pane(id))
            .map(|p| p.isolation.clone())
            .or_else(|| ti.and_then(|ti| sp?.tabs.get(ti)?.isolation_new.clone()))
            .or_else(|| sp?.isolation_new.clone())
            .unwrap_or_default()
    }
}

fn other(e: impl Into<String>) -> std::io::Error {
    std::io::Error::other(e.into())
}

fn set(env: &mut Vec<(String, String)>, k: &str, v: String) {
    env.retain(|(n, _)| n != k);
    env.push((k.to_string(), v));
}

/// The pane's argv: unchanged when open, else `nerd --pane-exec` with everything it needs as arguments (sudo resets the environment).
pub fn wrap(id: PaneId, argv: &[String], cwd: &Path, iso: &Isolation, env: &mut Vec<(String, String)>) -> std::io::Result<Vec<String>> {
    if iso.is_open() {
        return Ok(argv.to_vec());
    }
    env.retain(|(k, _)| k != "NERD_STATE");
    // The broker strips TMUX from every pane; the wrapper still denies the socket it names.
    if let Ok(t) = std::env::var("TMUX") {
        set(env, "NERD_OUTER_TMUX", t);
    }
    let var = |env: &[(String, String)], k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let network = match iso.network {
        Network::Open => "open",
        Network::None => "none",
        Network::Providers(_) => "provider",
    };
    let mut flags: Vec<String> = ["--pane", &id.to_string(), "--network", network].map(String::from).into();
    if let Network::Providers(agents) = &iso.network {
        let net = providers_net(agents).map_err(other)?;
        flags.extend(["--hosts".into(), crate::proxy::Net::env(&net.hosts, &net.ports)]);
    }
    let (head, bin, msock, uid, tail) = match &iso.files {
        Files::Account(name) => {
            if !crate::policy::current().accounts.iter().any(|a| &a.name == name) {
                return Err(other(format!("{name} is not an admitted account")));
            }
            // Checked again at every spawn: the pane never starts against a door that failed them.
            let sock = ensure_shared()?;
            let shell = login_shell(name).ok_or_else(|| other(format!("{name} has no login shell")))?;
            let exe = std::env::current_exe()?;
            // A folder that is not root's is not fixed by installing again, so only the copy's own faults name the commands.
            verify_root_copy(Path::new(ROOT_COPY), &exe, 0, Path::new("/")).map_err(|e| match e.kind() {
                std::io::ErrorKind::PermissionDenied => other(format!("{e}, so panes of other accounts cannot start")),
                _ => other(format!("{e}; run: {}", install_commands(&exe).join(" && "))),
            })?;
            let bin = ROOT_COPY.to_string();
            let (sock, uid) = (sock.to_string_lossy().into_owned(), crate::policy::owner_uid().to_string());
            set(env, "NERD_MSOCK", sock.clone());
            set(env, "NERD_MSOCK_UID", uid.clone());
            // The account's own login shell runs: the pane's argv is the owner's.
            (["/usr/bin/sudo", "-u", name, "-i", &bin].map(String::from).to_vec(), bin, sock, uid, vec![shell, "-l".into()])
        }
        _ => {
            let msock = var(env, "NERD_MSOCK").unwrap_or_else(|| crate::session::msock_path().to_string_lossy().into_owned());
            let uid = var(env, "NERD_MSOCK_UID").unwrap_or_else(|| crate::policy::owner_uid().to_string());
            (vec![exe.clone()], exe, msock, uid, argv.to_vec())
        }
    };
    let files = if iso.files == Files::Folder { "folder" } else { "everything" };
    flags.extend(["--files", files, "--cwd", &cwd.to_string_lossy(), "--msock", &msock, "--msock-uid", &uid, "--bin", &bin].map(String::from));
    flags.extend(["--sock".into(), crate::session::socket_path().to_string_lossy().into_owned()]);
    // The plugins this server let in: a folder put in since never reaches the pane's profile.
    flags.extend(["--plugins".into(), crate::agents::all().iter().filter(|m| !m.builtin).map(|m| m.name.as_str()).collect::<Vec<_>>().join(",")]);
    if let Ok(dump) = std::env::var("NERD_HOOK_DUMP") {
        flags.extend(["--dump".into(), dump]);
    }
    set(env, "NERD_BIN", bin);
    Ok(head.into_iter().chain(["--pane-exec".into()]).chain(flags).chain(["--".to_string()]).chain(tail).collect())
}

static SHARED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// What a pane set to "only these providers" reaches: the chosen agents' hosts, or their chosen providers' hosts, on the ports they all name.
pub fn providers_net(entries: &[String]) -> Result<crate::proxy::Net, String> {
    resolve(entries, |a| crate::agents::get(a).map(|m| m.agent.network).unwrap_or_default())
}

/// A group that is gone or unknown is refused, never read as the whole agent.
fn resolve(entries: &[String], network_of: impl Fn(&str) -> crate::agents::AgentNetwork) -> Result<crate::proxy::Net, String> {
    use crate::agents::Network::Internet;
    let (chosen, bad) = crate::policy::chosen(entries);
    if let Some(e) = bad.first() {
        return Err(format!("{e:?} is not an agent or an agent/provider"));
    }
    let mut nets = Vec::new();
    for (agent, groups) in &chosen {
        let n = network_of(agent);
        let net = match (groups, &n.net) {
            (None, _) | (Some(_), crate::agents::Network::None | crate::agents::Network::Localhost) => n.net,
            (Some(_), Internet { .. }) if n.providers.is_empty() => return Err(format!("{agent} has no providers to choose from")),
            (Some(groups), Internet { ports, .. }) => {
                let mut hosts = Vec::new();
                for g in groups {
                    let (_, h) = n.providers.iter().find(|(name, _)| name == g).ok_or_else(|| format!("{agent} has no provider {g} any more"))?;
                    hosts.extend(h.iter().cloned());
                }
                Internet { hosts, ports: ports.clone() }
            }
        };
        nets.push((agent.as_str(), net));
    }
    merge(nets.into_iter())
}

/// The proxy keeps one port list for all its hosts, so agents naming different ports cannot share a pane.
fn merge<'a>(agents: impl Iterator<Item = (&'a str, crate::agents::Network)>) -> Result<crate::proxy::Net, String> {
    let (mut hosts, mut ports) = (Vec::new(), None::<(&str, Vec<u16>)>);
    for (agent, network) in agents {
        let crate::agents::Network::Internet { hosts: h, ports: p } = network else { return Err(format!("{agent} names no hosts")) };
        match &ports {
            Some((first, q)) if *q != p => return Err(format!("{first} and {agent} name different ports; choose them in separate panes")),
            Some(_) => {}
            None => ports = Some((agent, p)),
        }
        hosts.extend(h);
    }
    let (_, ports) = ports.ok_or("no provider is chosen")?;
    hosts.sort();
    hosts.dedup();
    Ok(crate::proxy::Net { hosts, ports })
}

/// `/tmp/nerd-<owner uid>/<instance>.msock`, where admitted accounts' panes reach messages: bound once, checked at every use,
/// and bound again only when it went missing.
pub fn ensure_shared() -> std::io::Result<PathBuf> {
    if std::env::var_os("NERD_SOCKET").is_some() || std::env::var_os("NERD_STATE_DIR").is_some() {
        return Err(other("other accounts need a server at the default state root"));
    }
    let uid = crate::policy::owner_uid();
    let dir = PathBuf::from(format!("/tmp/nerd-{uid}"));
    let mut bound = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(sock) = bound.as_ref()
        && verify_dir(&dir, uid).is_ok()
        && std::fs::symlink_metadata(sock).is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()))
    {
        return Ok(sock.clone());
    }
    let name = match crate::session::instance_name() {
        n if n.is_empty() => "main.msock".to_string(),
        n => format!("{n}.msock"),
    };
    let (listener, sock) = open_door(&dir, uid, &name).inspect_err(|e| crate::log::error(&format!("{e}; other accounts stay off")))?;
    if !crate::msock::start_shared(listener) {
        let _ = std::fs::remove_file(&sock);
        return Err(other("the message socket is not running, so other accounts stay off"));
    }
    crate::log::info(&format!("other accounts reach messages at {}", sock.display()));
    *bound = Some(sock.clone());
    Ok(sock)
}

/// The shared socket this server bound, at its stop.
pub fn remove_shared() {
    if let Some(sock) = SHARED.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = std::fs::remove_file(sock);
    }
}

/// An account's login shell from the user database.
fn login_shell(name: &str) -> Option<String> {
    let c = std::ffi::CString::new(name).ok()?;
    // SAFETY: a zeroed passwd is a valid value; getpwnam_r writes into it and `buf` only, and `out` points at `pw` or is null.
    let mut pw: nix::libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as nix::libc::c_char; 4096];
    let mut out: *mut nix::libc::passwd = std::ptr::null_mut();
    let r = unsafe { nix::libc::getpwnam_r(c.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
    if r != 0 || out.is_null() || pw.pw_shell.is_null() {
        return None;
    }
    // SAFETY: pw_shell points into `buf`, which is still alive.
    Some(unsafe { std::ffi::CStr::from_ptr(pw.pw_shell) }.to_string_lossy().into_owned()).filter(|s| !s.is_empty())
}

/// What a profile names, gathered once so tests can give their own.
struct Places {
    home: PathBuf,
    root: PathBuf,
    tmp: PathBuf,
    exe: PathBuf,
    /// Every agent's: the agent is chosen after the pane starts.
    data: Vec<PathBuf>,
    /// Every agent's settings folder, and the file beside it of the same name (`~/.claude.json`): not writable but for `data`.
    roots: Vec<PathBuf>,
    hook_files: Vec<PathBuf>,
    hook_dirs: Vec<PathBuf>,
    /// Terminals' configs the environment moved away from the places `RUN_LATER_DIRS` names.
    terminal_dirs: Vec<PathBuf>,
    terminal_files: Vec<PathBuf>,
    /// `/private/var/run`: launchd's ssh agent and Docker's socket.
    run: PathBuf,
    /// The pane's own `SSH_AUTH_SOCK`.
    agent: Option<PathBuf>,
    /// The server's own sockets by path: `NERD_SOCKET` may put them outside `root`.
    nerd: Vec<PathBuf>,
    /// The editor socket, which every pane reaches as the message socket: an editor nerd started connects there.
    esock: Option<PathBuf>,
    /// Control sockets of the terminal and multiplexers nerd runs inside, from the environment.
    outer: Vec<PathBuf>,
    /// The pane's own temp folder, tmux's, Zellij's and screen's too, when the wrapper made it.
    mux: Option<PathBuf>,
}

impl Places {
    /// What a This-folder-only pane may not write: files, and folders with all they hold.
    fn denied(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let files = [self.exe.clone()].into_iter().chain(RUN_LATER.iter().map(|f| self.home.join(f))).chain(self.terminal_files.iter().cloned()).chain(self.hook_files.iter().cloned()).chain(self.agent.clone());
        let dirs = [self.root.clone(), self.tmp.join("podman")].into_iter().chain(RUN_LATER_DIRS.iter().map(|d| self.home.join(d))).chain(self.terminal_dirs.iter().cloned()).chain(self.hook_dirs.iter().cloned());
        (files.collect(), dirs.collect())
    }

    /// Agents' data folders that hold a denied place, made when missing and their folder is there: one moved in whole would bring what runs later.
    fn make_agent_folders(&self) {
        let (files, dirs) = self.denied();
        for a in self.data.iter().filter(|a| !a.to_string_lossy().contains('*') && files.iter().chain(&dirs).any(|d| d != *a && d.starts_with(a))) {
            let _ = std::fs::create_dir(a);
        }
    }

    fn here(plugins: &BTreeSet<String>, mux: Option<&Path>) -> Result<Places, String> {
        let home = crate::paths::home().unwrap_or_default();
        if !home.is_absolute() || home == Path::new("/") {
            return Err("nerd has no home folder, so it cannot keep this pane out of ~/.ssh".into());
        }
        let agents = crate::agents::load_admitting(&crate::paths::state_root().join("plugins"), &|n| plugins.contains(n));
        let (mut terminal_dirs, terminal_files) = crate::presets::config_places();
        terminal_dirs.retain(|d| !RUN_LATER_DIRS.iter().any(|r| home.join(r) == *d));
        Ok(Places {
            root: crate::paths::state_root(),
            tmp: tmp_dir(),
            exe: std::env::current_exe().map_err(|e| e.to_string())?,
            data: agents.iter().flat_map(|m| m.data_paths(&home)).collect(),
            roots: agents.iter().flat_map(|m| m.dir(&home).into_iter().chain(m.agent.data.iter().filter_map(|d| crate::agents::data_root(d)).map(|r| home.join(r)))).flat_map(|r| [r.with_extension("json"), r]).collect(),
            hook_files: agents.iter().filter_map(|m| m.config(&home)).collect(),
            hook_dirs: agents.iter().filter_map(|m| m.dir(&home)).map(|d| d.join("hooks")).collect(),
            terminal_dirs,
            terminal_files,
            run: "/private/var/run".into(),
            agent: std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from).filter(|p| p.is_absolute()),
            nerd: Vec::new(),
            esock: None,
            outer: outer(|k| std::env::var(k).ok(), &tmp_dir(), crate::policy::owner_uid()),
            mux: mux.map(Path::to_path_buf),
            home,
        })
    }
}

/// `$TMPDIR` as this process was given it.
fn tmp_dir() -> PathBuf {
    PathBuf::from(std::env::var("TMPDIR").unwrap_or_else(|_| "/private/tmp".into()))
}

/// Where kitty, Zellij, screen and tmux outside the pane listen, as the environment names it.
fn outer(var: impl Fn(&str) -> Option<String>, tmp: &Path, uid: u32) -> Vec<PathBuf> {
    let inside = var("NERD_OUTER_TMUX").and_then(|t| t.split(',').next().map(PathBuf::from));
    let kitty = var("KITTY_LISTEN_ON").and_then(|v| v.strip_prefix("unix:").filter(|p| !p.is_empty() && !p.starts_with('@')).map(|p| tmp.join(p)));
    let dirs = ["ZELLIJ_SOCKET_DIR", "SCREENDIR"].map(|k| var(k).map(PathBuf::from));
    let tmux = var("TMUX_TMPDIR").filter(|t| !t.is_empty()).map(|t| Path::new(&t).join(format!("tmux-{uid}")));
    kitty.into_iter().chain(dirs.into_iter().flatten()).chain(tmux).chain(inside).filter(|p| p.is_absolute()).collect()
}

/// A folder of the pane's program alone, its `TMPDIR` and its multiplexers', named from `$TMPDIR` as given: from its canonical form socket paths grow too long.
fn mux_dir(tmp: &Path, pid: u32) -> PathBuf {
    tmp.join(format!("nm{pid}"))
}

/// The folder of its own a This-folder-only pane's wrapper made, which goes once its process `pid` has ended (the broker).
/// ceiling: a pane that an older nerd's broker still runs after an update leaves it until macOS clears old temp files; a pane opened after the update does not.
pub fn own_temp(argv: &[String], env: &[(String, String)], pid: u32) -> Option<PathBuf> {
    let at = argv.iter().position(|a| a == "--pane-exec")?;
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    argv.get(at + 1..end)?.chunks(2).any(|c| c == ["--files", "folder"]).then(|| {
        let tmp = env.iter().rev().find(|(k, _)| k == "TMPDIR").map_or_else(tmp_dir, |(_, v)| PathBuf::from(v));
        mux_dir(&tmp, pid)
    })
}

/// An empty 0700 `mux` with `s` inside; a leftover is replaced only when it is a real folder of `uid`'s.
fn fresh_mux(mux: &Path, uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    match std::fs::symlink_metadata(mux) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(m) if m.file_type().is_dir() && m.uid() == uid => std::fs::remove_dir_all(mux)?,
        Ok(_) => return Err(other(format!("{} is not a folder of this user's own", mux.display()))),
        Err(e) => return Err(e),
    }
    let mut b = std::fs::DirBuilder::new();
    b.mode(0o700);
    b.create(mux)?;
    b.create(mux.join("s"))
}

/// Under HOME, run later by a shell, git, ssh, an editor, tmux, a package manager or toolchain from its cache, launchd, LaunchServices or `defaults`, ahead on PATH, or read as instructions by an agent:
/// never writable, even when the pane's folder is HOME itself.
const RUN_LATER: &[&str] = &[".zshrc", ".zprofile", ".zshenv", ".zlogin", ".zlogout", ".bashrc", ".bash_profile", ".bash_login", ".bash_logout", ".profile", ".gitconfig", ".netrc", ".npmrc", ".cargo/config.toml", ".cargo/config", "rust-toolchain", "rust-toolchain.toml", "Cargo.toml", ".local/rust-toolchain", ".local/rust-toolchain.toml", ".local/Cargo.toml",
    "go.work", "package.json", "CLAUDE.md", "CLAUDE.local.md", "AGENTS.md",
    ".cargo/env", ".cargo/env.fish", ".cargo/env.nu", ".cargo/env.tcsh", ".cargo/env.xsh", ".cargo/env.ps1", ".cargo/credentials.toml", ".cargo/credentials", ".rustup/settings.toml", ".vimrc", ".tmux.conf", ".emacs", ".wezterm.lua"];
// ceiling: a denylist, so a cache that runs code and is not named here stays writable; an allowlist of the agents' own caches under ~/Library/Caches is the way past.
// ceiling: Cargo's and rustup's settings, go.work, package.json and Claude Code's instruction files are named only in HOME (Cargo's and rustup's in ~/.local too), so a pane whose folder holds projects (~/dev) may still put them above those projects; denying them in every folder above a project is the way past.
// ceiling: Cargo's and rustup's own files are named under ~/.cargo and ~/.rustup, so a `CARGO_HOME` or `RUSTUP_HOME` set elsewhere is not covered; reading the variables is the way past.
const RUN_LATER_DIRS: &[&str] = &[
    ".config/git", ".config/fish", "Library/LaunchAgents", "Applications", ".ssh", ".aws", ".gnupg", ".docker", ".kube", ".azure", ".config/gh", ".config/gcloud", ".cargo/bin", ".local/bin", ".local/.cargo",
    ".cargo/registry", ".cargo/git", ".rustup/toolchains",
    // The programs behind `~/.local/bin` links: Claude Code's versions, uv's tools and Pythons; and Python's user site-packages, in ~/.local/lib or, for the system's and Homebrew's framework Pythons, ~/Library/Python.
    // ceiling: other targets of `~/.local/bin` links are not resolved, so one outside these folders stays writable to a pane whose folder holds it; resolving each link when the profile is built is the way past.
    ".local/share/claude", ".local/share/uv", ".local/lib", "Library/Python",
    ".vim", ".config/nvim", ".config/tmux", ".emacs.d", "Library/Preferences", ".pyenv/shims", ".rbenv/shims", ".nvm", ".bun/bin", "go/bin", ".volta/bin", ".deno/bin", ".asdf/shims", ".local/share/nvim",
    "Library/Caches/pnpm", "Library/Caches/uv", "Library/Caches/deno", "Library/Caches/go-build", "Library/Caches/ms-playwright", "Library/Caches/pypoetry", "Library/Caches/Yarn", "Library/Caches/node-gyp",
    "Library/Caches/pip", "Library/Caches/Cypress", "Library/Caches/org.swift.swiftpm", "Library/Caches/copilot", "go/pkg/mod",
    // The system Python's bytecode, Homebrew's downloads and bootsnap, compiler caches, downloaded build tools.
    "Library/Caches/com.apple.python", "Library/Caches/Homebrew", "Library/Caches/ccache", "Library/Caches/Mozilla.sccache", "Library/Caches/esbuild",
    "Library/Caches/bazelisk", "Library/Caches/Coursier",
    // Homebrew's settings: brew.env, which every brew run loads, trust.json, its tap trust list, and services/<formula>.env, loaded into launchd jobs.
    // ceiling: brew reads `$XDG_CONFIG_HOME/homebrew` (or `$HOMEBREW_XDG_CONFIG_HOME/homebrew`) instead when set, so a value other than `~/.config` is not covered; reading the variable is the way past.
    ".homebrew", ".config/homebrew",
    // Agents' own: sourced before each command, ahead on PATH, downloaded tools, git repos the agent runs git in, tasks other sessions take up.
    ".claude/shell-snapshots", ".claude/session-env", ".codex/shell_snapshots", ".codex/tmp", ".codex/.tmp", ".gemini/tmp/bin", ".gemini/history", ".local/share/opencode/snapshot", ".claude/tasks",
    // Terminals' configs, which start programs and which `nerd --preset` edits.
    ".config/ghostty", "Library/Application Support/com.mitchellh.ghostty", ".config/kitty", ".config/wezterm", "Library/Application Support/iTerm2/DynamicProfiles",
];
/// Under HOME, sockets that act as the owner outside the pane: ssh agents and connections, gpg-agent, git's credential cache, Docker, colima, OrbStack, Rancher, lima, podman, WezTerm, iTerm2, screen.
const SOCKETS: &[&str] = &[
    ".ssh", ".gnupg", ".cache/git/credential", ".git-credential-cache", ".docker", "Library/Containers/com.docker.docker", ".colima", ".orbstack", ".rd", ".lima", "Library/Application Support/rancher-desktop", ".local/share/containers/podman",
    "Library/Group Containers/2BUA8C4S2C.com.1password/t", "Library/Containers/com.maxgoedjen.Secretive.SecretAgent", ".local/share/wezterm", "Library/Application Support/iTerm2", ".screen",
];
/// The part of SOCKETS whose folders hold a terminal's or multiplexer's sockets: a pane writes there no more than it connects.
const MUX_HOMES: &[&str] = &[".local/share/wezterm", "Library/Application Support/iTerm2", ".screen"];
const UNREAD:&[&str] = &[".ssh", ".aws", ".gnupg", ".netrc", ".docker", ".kube", ".azure", ".config/gh", ".config/gcloud", "Library/Mail", "Library/Messages", "Library/Cookies"];

/// ceiling: LaunchServices (`open`), launchd, AppleEvents, cfprefsd and the Automator, Shortcuts and user-script runners act outside the pane, so asking them is refused; an allow-default profile closes only these, raw XPC and unknown launchers stay open; the way past is deny default with a Mach-service allowlist.
const LAUNCH: &str = "(deny lsopen)\n(deny job-creation)\n(deny appleevent-send)\n(deny user-preference-write)\n\
    (deny mach-lookup (xpc-service-name \"com.apple.automator.xpc.runner\") (xpc-service-name \"com.apple.WorkflowKit.BackgroundShortcutRunner\") \
    (xpc-service-name \"com.apple.WorkflowKit.MacHelper\") (xpc-service-name \"com.apple.foundation.UserScriptService\") \
    (global-name \"com.apple.siri.VoiceShortcuts.xpc\") (global-name \"com.apple.shortcuts.systemshortcutservice.runner\") (global-name \"com.apple.siriactionsd.xpc\"))\n";

/// The pane's Seatbelt profile. An account pane passes `Everything` or `Account`: the account confines its files.
/// `sock`: the server's socket, whose plugin and broker sockets sit beside it; None from a wrapper an older server started.
#[allow(clippy::too_many_arguments)]
pub fn profile(files: &Files, network: &Network, cwd: &Path, msock: &Path, sock: Option<&Path>, port: Option<u16>, plugins: &BTreeSet<String>, mux: Option<&Path>) -> Result<String, String> {
    let nerd = sock.map(|s| ["sock", "psock", "xsock"].map(|e| crate::plugins::canon(&s.with_extension(e))).to_vec()).unwrap_or_default();
    let p = Places { nerd, esock: sock.map(|s| s.with_extension("esock")), ..Places::here(plugins, mux)? };
    if *files == Files::Folder {
        p.make_agent_folders();
    }
    text(&p, files, network, cwd, msock, port)
}

/// At hook install: the agent's folders a This-folder-only pane could otherwise move in whole.
pub fn make_agent_folders(data: Vec<PathBuf>, home: &Path) {
    if let Ok(p) = Places::here(&crate::agents::admitted(), None) {
        Places { data, home: home.to_path_buf(), ..p }.make_agent_folders();
    }
}

/// Gemini claims `~/.gemini/history/<slug>` with an owner file for each folder it runs in and runs git there, so a pane may not write it: made here, before the profile, for every such pane (Gemini starts later, from its shell).
/// ceiling: follows Gemini 0.67's project registry; a Gemini that names these folders otherwise stops at ~/.gemini/history in such a pane, and following its new rule here is the way past.
/// ceiling: made for the pane's folder only, so Gemini started in a folder below it stops at ~/.gemini/history; making it when the pane's shell changes folder is the way past.
fn gemini_history(home: &Path, cwd: &Path) -> std::io::Result<()> {
    let g = home.join(".gemini");
    if !g.is_dir() {
        return Ok(());
    }
    // Gemini's form on macOS: the real path, case kept; owner files are compared exactly.
    let real = std::fs::canonicalize(cwd)?;
    let me = real.to_string_lossy().into_owned();
    let bases = [g.join("tmp"), g.join("history")];
    // None: no owner; Err: unreadable, which Gemini takes as another's.
    let owner = |d: &Path| match small(&d.join(".project_root"), 4096) {
        Ok(s) => Ok(Some(s.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let free = |slug: &str| bases.iter().all(|b| owner(&b.join(slug)).is_ok_and(|o| o.is_none_or(|o| o == me)));
    let form = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let reg: serde_json::Value = match small(&g.join("projects.json"), 1 << 20) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Value::Null,
        Err(_) => return Ok(()),
    };
    // As Gemini: one name not of its form and the whole registry counts as empty.
    let projects = reg.get("projects").and_then(|p| p.as_object()).filter(|p| p.values().all(|v| v.as_str().is_some_and(form))).cloned().unwrap_or_default();
    let mapped = projects.get(&me).and_then(|v| v.as_str()).filter(|s| free(s)).map(String::from);
    let found = || {
        for b in &bases {
            for e in std::fs::read_dir(b).into_iter().flatten().flatten().take(10_000) {
                match owner(&e.path()) {
                    Ok(Some(o)) if o == me => return Some(e.file_name().to_string_lossy().into_owned()).filter(|s| form(s)),
                    Ok(_) => {}
                    // Gemini stops looking in a folder at the first owner file it cannot read.
                    Err(_) => break,
                }
            }
        }
        None
    };
    let slug = match mapped.or_else(found) {
        Some(s) => s,
        None => {
            let name = real.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let base: String = name.split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-");
            let base = if base.is_empty() { "project".to_string() } else { base };
            let taken: BTreeSet<&str> = projects.iter().filter(|(k, _)| **k != me).filter_map(|(_, v)| v.as_str()).collect();
            match (0..10_000).map(|n| if n == 0 { base.clone() } else { format!("{base}-{n}") }).find(|c| !taken.contains(c.as_str()) && free(c)) {
                Some(s) => s,
                None => return Ok(()),
            }
        }
    };
    let d = g.join("history").join(&slug);
    match std::fs::symlink_metadata(&d) {
        Ok(m) if !m.file_type().is_dir() => return Ok(()),
        Ok(_) => {}
        Err(_) => std::fs::create_dir_all(&d)?,
    }
    if owner(&d)?.is_none() {
        std::fs::OpenOptions::new().write(true).create_new(true).open(d.join(".project_root"))?.write_all(me.as_bytes())?;
    }
    Ok(())
}

/// A regular file of at most `max` bytes, opened without following a link or waiting on a pipe: a pane may have planted either.
fn small(p: &Path, max: u64) -> std::io::Result<String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK).open(p)?;
    let m = f.metadata()?;
    if !m.is_file() || m.len() > max {
        return Err(other(format!("{} is not a small regular file", p.display())));
    }
    let mut s = String::new();
    f.take(max).read_to_string(&mut s)?;
    Ok(s)
}

fn rules(kind: &str, ps: impl IntoIterator<Item = PathBuf>) -> Result<String, String> {
    raw_rules(kind, ps.into_iter().map(|p| canon(&p)))
}

/// Paths as given: a link itself, not where it points.
fn raw_rules(kind: &str, ps: impl IntoIterator<Item = PathBuf>) -> Result<String, String> {
    ps.into_iter().map(|p| quote(&p).map(|s| format!(" ({kind} {s})"))).collect()
}

/// A data path as a rule: a subpath, or a regex when its last part has a `*` (`~/.copilot/session-store.db*`).
fn data_rules(ps: &[PathBuf]) -> Result<String, String> {
    ps.iter()
        .map(|p| match p.file_name().map(|n| n.to_string_lossy()).filter(|n| n.contains('*')) {
            Some(name) => {
                let dir = canon(p.parent().unwrap_or(Path::new("/")));
                quote(&dir)?;
                let name = name.split('*').map(crate::plugins::regex_escape).collect::<Vec<_>>().join("[^/]*");
                Ok(format!(" (regex #\"^{}/{name}$\")", crate::plugins::regex_escape(&dir.to_string_lossy())))
            }
            None => rules("subpath", [p.clone()]),
        })
        .collect()
}

fn text(p: &Places, files: &Files, network: &Network, cwd: &Path, msock: &Path, port: Option<u16>) -> Result<String, String> {
    let root = canon(&p.root);
    let tmp = canon(&p.tmp);
    let msock = quote(&canon(msock))?;
    // Only its folder is resolved: a link planted at the editor socket's or the mux path must not become what the allows name.
    let in_folder = |s: &PathBuf| quote(&canon(s.parent().unwrap_or(Path::new("/"))).join(s.file_name().unwrap_or_default()));
    let esock = p.esock.as_ref().map(|e| in_folder(e).map(|e| format!(" (literal {e})"))).transpose()?.unwrap_or_default();
    let mux = p.mux.as_ref().map(in_folder).transpose()?;
    let mux_allow = |op: &str| mux.as_ref().map_or(String::new(), |m| format!("(allow {op} (subpath {m}))\n"));
    let tmp_re = crate::plugins::regex_escape(&tmp.to_string_lossy());
    // Where tmux, Zellij, screen and shared daemons (Codex's) keep sockets other programs trust: a pane may neither plant nor reach one there.
    let muxes = format!(
        " (regex #\"^/private/tmp/tmux-[0-9]+(/|$)\") (regex #\"^/private/tmp/zellij-[0-9]+(/|$)\") (regex #\"^/private/tmp/u?screens(/|$)\") \
         (regex #\"^{tmp_re}/zellij-[0-9]+(/|$)\") (regex #\"^{tmp_re}/\\.screen(/|$)\") (regex #\"^{tmp_re}/nm[0-9]+(/|$)\") \
         (regex #\"^/private/tmp/codex-daemon-[0-9]+(/|$)\") (regex #\"^{tmp_re}/codex-daemon-[0-9]+(/|$)\") (regex #\"^/private/tmp/codex-rc-[^/]+(/|$)\") (regex #\"^{tmp_re}/codex-rc-[^/]+(/|$)\"){}",
        rules("subpath", p.outer.iter().cloned())?
    );
    // Allow default: a pane needs its tty. The last matching rule wins, so the denies after the allows hold.
    let mut out = format!("(version 1)\n(allow default)\n{LAUNCH}");
    if *files == Files::Folder {
        // Temp folders and caches stay writable: compilers, package managers and agents need them.
        let writes = [cwd.to_path_buf(), tmp.clone(), "/private/tmp".into(), "/private/var/folders".into(), p.home.join("Library/Caches")];
        // A folder holding HOME writes no dot entry, ~/Library or ~/bin there but caches and the data paths below.
        let home = canon(&p.home);
        quote(&home)?;
        let esc = crate::plugins::regex_escape(&home.to_string_lossy());
        let dots = if home.starts_with(canon(cwd)) {
            format!(
                "(deny file-write* (regex #\"^{esc}/\\.[^/]\"){})\n(allow file-write*{})\n",
                rules("subpath", ["Library", "bin"].map(|d| home.join(d)))?,
                rules("subpath", writes[1..].iter().cloned())?
            )
        } else {
            String::new()
        };
        let (literal, dirs) = p.denied();
        // rules() resolves a link (Homebrew's nerd, a linked cache or dotfile folder) to its target; the link itself is denied too.
        let raw = |a: &Path| a.parent().zip(a.file_name()).map(|(up, n)| canon(up).join(n));
        let links: Vec<PathBuf> = p.roots.iter().chain(&dirs).chain(&literal).filter_map(|d| raw(d).filter(|r| *r != canon(d))).collect();
        // The door other accounts exec nerd from, Claude Code's message sockets, agents' memory (Claude, Qwen), Codex's databases shared by its sessions (queued prompts, remote control) and Qwen's workflow scripts a resume runs, which the owner's own sessions read.
        let mut doors: Vec<(PathBuf, &[&str], &str)> = vec![
            ("/private/tmp".into(), &["nerd-[0-9]+"], "(/|$)"),
            ("/private/tmp".into(), &["cc-socks"], ""),
            (tmp.clone(), &["cc-socks"], ""),
            (home.clone(), &["\\.[^/]+", "projects", "[^/]+", "memory"], "(/|$)"),
            (home.clone(), &["\\.codex", "[^/]*\\.sqlite"], ""),
            (home.clone(), &["\\.qwen", "projects", "[^/]+", "workflows"], "(/|$)"),
        ];
        // A linked agent folder (Stow's ~/.claude) is allowed at its target, so the doors under HOME are denied there too.
        let fits = |part: &str, name: &str| match part {
            "[^/]+" => !name.is_empty(),
            "\\.[^/]+" => name.len() > 1 && name.starts_with('.'),
            _ => part == crate::plugins::regex_escape(name),
        };
        for r in p.roots.iter().chain(&p.data) {
            let Ok(rel) = r.strip_prefix(&p.home) else { continue };
            if canon(r) == home.join(rel) {
                continue;
            }
            let names: Vec<String> = rel.iter().map(|n| n.to_string_lossy().into_owned()).collect();
            for i in 3..6 {
                let (_, parts, end) = doors[i];
                if names.len() < parts.len() && names.iter().zip(parts).all(|(n, part)| fits(part, n)) {
                    doors.push((canon(r), &parts[names.len()..], end));
                }
            }
        }
        let re = |base: &Path, parts: &[&str], end: &str| format!(" (regex #\"^{}/{}{end}\")", crate::plugins::regex_escape(&base.to_string_lossy()), parts.join("/"));
        // Seatbelt checks a rename against the moved path, not its folder: every folder above a denied place keeps its name and gets no link put in its place.
        let mut above = std::collections::BTreeSet::new();
        for d in p.roots.iter().chain(&dirs).chain(&literal) {
            above.extend(canon(d).ancestors().skip(1).map(Path::to_path_buf));
            for a in d.ancestors().skip(1) {
                above.extend(canon(a).ancestors().map(Path::to_path_buf));
                above.extend(raw(a));
            }
        }
        above.extend(doors.iter().flat_map(|(base, ..)| canon(base).ancestors().map(Path::to_path_buf).collect::<Vec<_>>()));
        let door_parents: String = doors.iter().flat_map(|(base, parts, _)| (1..parts.len()).map(move |i| re(base, &parts[..i], "$"))).collect();
        // Agents make their own folders, so only a link is refused there; the named ones are made at hook install and before each pane starts (make_agent_folders).
        // ceiling: a missing `~/.<agent>/projects` or project folder in it can still be renamed in whole from a writable one, with memory or Qwen's workflow scripts inside: Seatbelt sees that as creating the folder; so can a named one deleted outside a pane, until the next pane starts.
        // ceiling: only a place's own path and its first link are denied, so a chain whose middle link sits in a writable folder can be pointed elsewhere and a dangling denied link's future target stays writable; resolving each link in turn is the way past.
        let data: Vec<PathBuf> = p.data.iter().map(|d| canon(d)).collect();
        let (theirs, fixed): (Vec<PathBuf>, Vec<PathBuf>) = above.iter().cloned().partition(|a| data.iter().any(|d| a.starts_with(d)));
        out += &format!(
            "(deny file-write*)\n(allow file-write*{} (regex #\"^/dev/\"))\n{dots}(deny file-write*{})\n(allow file-write*{})\n(deny file-write*{}{}{})\n\
             (deny file-write-unlink{}{door_parents})\n(deny file-write-create{})\n(deny file-write-create (require-all (vnode-type SYMLINK) (require-any{}{door_parents})))\n\
             (deny file-write*{muxes}{})\n{}(deny file-read-data{})\n",
            rules("subpath", writes)?,
            rules("subpath", p.roots.iter().cloned())?,
            data_rules(&p.data)?,
            rules("subpath", dirs)?,
            rules("literal", literal)? + &raw_rules("literal", links)?,
            doors.iter().map(|(base, parts, end)| re(base, parts, end)).collect::<String>(),
            raw_rules("literal", above)?,
            raw_rules("literal", fixed)?,
            raw_rules("literal", theirs)?,
            rules("subpath", MUX_HOMES.iter().map(|s| p.home.join(s)))?,
            mux_allow("file-write*"),
            rules("subpath", UNREAD.iter().map(|s| p.home.join(s)).chain([root.clone()]))?,
        );
    }
    match network {
        Network::Open if *files == Files::Folder => {
            // Known sockets stay refused inside the pane's folder, and no socket, nor a folder in the temp folders, leaves a place not the pane's: moved in, another program's would be reached.
            // ceiling: a folder holding another program's socket in ~/Library/Caches or /private/var/folders outside the temp folder can be moved whole into the pane's folders and that socket reached; refusing folder renames there, which package managers rely on, is the way past.
            let run = canon(&p.run);
            // A folder holding HOME or a temp folder would bring every socket below it.
            let real = canon(cwd);
            let own = ![canon(&p.home), "/private/tmp".into(), "/private/var/folders".into(), tmp.clone()].iter().any(|t| t.starts_with(&real));
            let cwd = rules("subpath", [cwd.to_path_buf()])?;
            let (head, tail) = (
                format!("(regex #\"^/private/tmp/cc-socks\") (regex #\"^{tmp_re}/cc-socks\") (regex #\"^{}/com\\.apple\\.launchd\\.[^/]+/Listeners$\")", crate::plugins::regex_escape(&run.to_string_lossy())),
                rules("literal", [run.join("docker.sock")].into_iter().chain(p.agent.clone()).chain(p.nerd.iter().cloned()))?
                    + &rules("subpath", [root.clone(), p.home.join(".codex"), tmp.join("podman")].into_iter().chain(SOCKETS.iter().map(|s| p.home.join(s))))?,
            );
            let not_mux = mux.as_ref().map_or(String::new(), |m| format!(" (require-not (subpath {m}))"));
            // ceiling: only folders right in the temp folders stay put, so a socket in a folder below them can still be carried in (refusing every depth breaks more cleanup); a bare `mktemp -d` folder in $TMPDIR is free too, as macOS's mktemp ignores TMPDIR, so another program's socket in one is exposed; one made by `mktemp -d -t` or from a /tmp template is left behind empty.
            let shared = format!(" (regex #\"^/private/tmp/[^/]+$\") (require-all (regex #\"^{tmp_re}/[^/]+$\") (require-not (regex #\"^{tmp_re}/tmp\\.{}$\")))", "[A-Za-z0-9]".repeat(10));
            let (keep, cwd_allow) = if own { (format!(" (require-not{cwd})"), format!("(allow network-outbound{cwd})\n")) } else { Default::default() };
            out += &format!(
                "(deny file-write-unlink (require-all (vnode-type SOCKET){keep}{not_mux}))\n(deny file-write-unlink (require-all (vnode-type SOCKET) (require-any {head}{tail})))\n\
                 (deny file-write-unlink (require-all (vnode-type DIRECTORY) (require-any{shared}){keep}{not_mux}))\n\
                 (deny network-outbound (remote unix-socket))\n{cwd_allow}(deny network-outbound {head}{muxes}{tail})\n\
                 (allow network-outbound (literal {msock}){esock} (literal \"/private/var/run/mDNSResponder\") (literal \"/private/var/run/syslog\"))\n{}",
                mux_allow("network-outbound"),
            );
        }
        Network::Open => {}
        Network::None | Network::Providers(_) => {
            let local = match (network, port) {
                (Network::None, _) => "*".to_string(),
                (_, Some(port)) => port.to_string(),
                _ => return Err("only these providers needs the proxy's port".into()),
            };
            out += &format!("(deny network*)\n(allow network-bind network-inbound (local unix-socket))\n(allow network-outbound (literal {msock}){esock})\n(allow network-outbound (remote ip \"localhost:{local}\"))\n");
        }
    }
    Ok(out)
}

/// `/tmp/nerd-<n>` when `msock` is inside one, with `n`.
fn shared_dir_of(msock: &Path) -> Option<(&Path, &str)> {
    let dir = msock.parent()?;
    let n = dir.file_name()?.to_str()?.strip_prefix("nerd-")?;
    matches!(dir.parent()?.to_str()?, "/tmp" | "/private/tmp").then_some((dir, n))
}

/// The directory is nerd's own: a real directory, owned by `uid`, mode exactly 0711.
fn verify_dir(dir: &Path, uid: u32) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(dir)?;
    let mode = m.mode() & 0o7777;
    if !m.file_type().is_dir() || m.uid() != uid || mode != 0o711 {
        return Err(other(format!("{} is not nerd's own (owner {}, mode {mode:o})", dir.display(), m.uid())));
    }
    Ok(())
}

/// The nerd account panes run: sudo execs it after asking for a password, so only root may change it.
/// Not under /usr/local: Intel Homebrew gives that folder to the user.
pub const ROOT_COPY: &str = "/Library/Application Support/nerd/bin/nerd";

/// What the owner runs once, and again after each update, to put this nerd at `ROOT_COPY`.
pub fn install_commands(exe: &Path) -> [String; 2] {
    let dir = Path::new(ROOT_COPY).parent().unwrap_or(Path::new("/")).display().to_string();
    [format!("sudo install -d -o root -g wheel -m 755 \"{dir}\""), format!("sudo install -o root -g wheel -m 755 {} \"{ROOT_COPY}\"", exe.display())]
}

/// `at` is a regular file and every folder above it up to `top` a real one, all owned by `owner` (root in use) and
/// writable by nobody else, with the same bytes as `exe`: a folder anyone else may write could be renamed away and
/// replaced while sudo asks for the password.
fn verify_root_copy(at: &Path, exe: &Path, owner: u32, top: &Path) -> std::io::Result<()> {
    let say = |why: &str| other(format!("{} {why}", at.display()));
    for dir in at.ancestors().skip(1) {
        let d = std::fs::symlink_metadata(dir).map_err(|_| say("is missing"))?;
        if !d.file_type().is_dir() || d.uid() != owner || d.mode() & 0o022 != 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{} is not a folder only root can change", dir.display())));
        }
        if dir == top {
            break;
        }
    }
    let m = std::fs::symlink_metadata(at).map_err(|_| say("is missing"))?;
    if !m.file_type().is_file() || m.uid() != owner || m.mode() & 0o022 != 0 {
        return Err(say("is not a file only root can change"));
    }
    let same = m.len() == std::fs::metadata(exe)?.len() && {
        use std::io::Read as _;
        let (mut a, mut b) = (std::io::BufReader::new(std::fs::File::open(at)?), std::io::BufReader::new(std::fs::File::open(exe)?));
        let (mut x, mut y) = ([0u8; 65536], [0u8; 65536]);
        loop {
            let n = a.read(&mut x)?;
            if n == 0 {
                break true;
            }
            b.read_exact(&mut y[..n])?;
            if x[..n] != y[..n] {
                break false;
            }
        }
    };
    if !same {
        return Err(say("is not the nerd that runs now"));
    }
    Ok(())
}

/// Makes `dir` (mode 0711) or checks the one there, and binds `name` there, open to every account.
fn open_door(dir: &Path, uid: u32, name: &str) -> std::io::Result<(std::os::unix::net::UnixListener, PathBuf)> {
    use std::os::unix::fs::DirBuilderExt as _;
    match std::fs::DirBuilder::new().mode(0o711).create(dir) {
        // The umask may have taken bits off; /tmp is sticky, so nobody else can swap it meanwhile.
        Ok(()) => std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    verify_dir(dir, uid)?;
    // A copy an earlier build put here; unlink takes a link itself, never what it points at.
    let _ = std::fs::remove_file(dir.join("nerd"));
    let sock = dir.join(name);
    let _ = std::fs::remove_file(&sock);
    let l = std::os::unix::net::UnixListener::bind(&sock)?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666))?;
    Ok((l, sock))
}

fn fail(why: impl std::fmt::Display) -> ! {
    let _ = writeln!(std::io::stderr(), "nerd: {why}");
    std::process::exit(1)
}

/// The first data path that exists and cannot be written here.
fn unwritable(data: &[PathBuf]) -> Option<&Path> {
    data.iter().map(PathBuf::as_path).find(|p| match std::fs::metadata(p) {
        // Asked, not tried: the profile may refuse removing a probe file made here, which would then stay.
        Ok(m) if m.is_dir() => nix::unistd::access(*p, nix::unistd::AccessFlags::W_OK).is_err() || std::fs::canonicalize(p).is_ok_and(|c| !crate::sandbox::may_write(&c)),
        Ok(_) => std::fs::OpenOptions::new().append(true).open(p).is_err(),
        Err(_) => false,
    })
}

/// Applies `profile` and execs `cmd`; returns only on failure.
fn become_pane(mut cmd: std::process::Command, profile: Option<&str>, data: &[PathBuf]) -> std::io::Error {
    use std::os::unix::process::CommandExt as _;
    // Whatever nerd was started under (nohup, a background job), the pane's program gets the default dispositions.
    for s in [Signal::SIGHUP, Signal::SIGINT, Signal::SIGQUIT, Signal::SIGTERM, Signal::SIGPIPE] {
        // SAFETY: setting dispositions installs no handler.
        let _ = unsafe { signal(s, SigHandler::SigDfl) };
    }
    if let Some(p) = profile
        && let Err(e) = crate::sandbox::apply_text(p)
    {
        return other(format!("sandbox not applied: {e}"));
    }
    // An agent that cannot write its session folder must be visible, not silent.
    if let Some(p) = unwritable(data) {
        let _ = writeln!(std::io::stderr(), "nerd: {} is not writable in this pane", p.display());
    }
    cmd.exec()
}

static CHILD: AtomicI32 = AtomicI32::new(0);

/// A hangup or a stop reaches the pane's program, which is in a group of its own.
extern "C" fn pass_on(sig: nix::libc::c_int) {
    // SAFETY: kill is async-signal-safe.
    unsafe { nix::libc::kill(CHILD.load(Ordering::Relaxed), sig) };
}

/// `nerd --pane-exec <flags> -- <argv>`: the pane's own environment, its profile, then its program; forked off a proxy for "only these providers".
pub fn pane_exec_main(args: &[String]) -> std::io::Result<()> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let (flags, argv) = (&args[..end], args.get(end + 1..).unwrap_or_default());
    let get = |k: &str| flags.chunks(2).find(|c| c[0] == k).and_then(|c| c.get(1)).map(String::as_str);
    let need = |k: &str| get(k).unwrap_or_else(|| fail(format!("--pane-exec: no {k}")));
    let Some(program) = argv.first() else { fail("--pane-exec: no program given") };
    let pane: PaneId = need("--pane").parse().unwrap_or_else(|_| fail("--pane-exec: --pane is not a number"));
    let uid: u32 = need("--msock-uid").parse().unwrap_or_else(|_| fail("--pane-exec: --msock-uid is not a number"));
    let msock = PathBuf::from(need("--msock"));
    let cwd = PathBuf::from(need("--cwd"));
    if let Some((dir, n)) = shared_dir_of(&msock)
        && (n != uid.to_string() || verify_dir(dir, uid).is_err())
    {
        fail(format!("{} is not nerd's own; this pane does not start", dir.display()));
    }
    let files = match need("--files") {
        "folder" => Files::Folder,
        "everything" => Files::Everything,
        f => fail(format!("--pane-exec: --files {f}?")),
    };
    let mut cmd = crate::spawn::cmd(program);
    cmd.args(&argv[1..]).env("NERD_PANE", pane.to_string()).env("NERD_MSOCK", &msock).env("NERD_MSOCK_UID", uid.to_string()).env("NERD_BIN", need("--bin")).env_remove("NERD_STATE").env_remove("NERD_OUTER_TMUX");
    if let Some(d) = get("--dump") {
        cmd.env("NERD_HOOK_DUMP", d);
    }
    // An older server names none: then the plugins let in on disk.
    let plugins: BTreeSet<String> = get("--plugins").map_or_else(crate::agents::admitted, |p| p.split(',').filter(|n| !n.is_empty()).map(String::from).collect());
    // Named once, before any fork: the profile, the folder and the variables name the same one.
    let mux = mux_dir(&tmp_dir(), std::process::id());
    let mux = match files {
        Files::Folder => match fresh_mux(&mux, crate::policy::owner_uid()) {
            Ok(()) => {
                // The slash ends it as macOS's own TMPDIR does: some programs append a name without one.
                cmd.env("TMPDIR", format!("{}/", mux.display())).env("TMUX_TMPDIR", &mux).env("ZELLIJ_SOCKET_DIR", &mux).env("SCREENDIR", mux.join("s")).env("HOMEBREW_TEMP", &mux);
                // Codex opens databases of its own here: those in ~/.codex, which its other sessions read, stay read-only to the pane.
                cmd.env("CODEX_SQLITE_HOME", &mux);
                Some(mux)
            }
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "nerd: no temp folder of this pane's own: {e}");
                None
            }
        },
        _ => None,
    };
    let data = if files == Files::Folder { Places::here(&plugins, mux.as_deref()).map(|p| p.data).unwrap_or_default() } else { Vec::new() };
    if files == Files::Folder
        && let Some(home) = crate::paths::home()
    {
        let _ = gemini_history(&home, &cwd);
    }
    let network = match need("--network") {
        "open" => Network::Open,
        "none" => Network::None,
        "provider" => Network::Providers(Vec::new()),
        n => fail(format!("--pane-exec: --network {n}?")),
    };
    if !matches!(network, Network::Providers(_)) {
        let confined = Isolation::profiled(&files, &network);
        let profile = profile(&files, &network, &cwd, &msock, get("--sock").map(Path::new), None, &plugins, mux.as_deref()).unwrap_or_else(|e| fail(e));
        fail(become_pane(cmd, confined.then_some(profile.as_str()), &data));
    }
    let net = crate::proxy::Net::parse(need("--hosts")).unwrap_or_else(|| fail("--pane-exec: --hosts does not parse"));
    let listeners = crate::proxy::bind().unwrap_or_else(|e| fail(format!("no port for the pane's proxy: {e}")));
    let port = listeners.0.local_addr()?.port();
    for k in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        cmd.env(k, format!("http://127.0.0.1:{port}"));
    }
    cmd.env("NODE_USE_ENV_PROXY", "1").env("NO_PROXY", "").env("no_proxy", "");
    let profile = profile(&files, &network, &cwd, &msock, get("--sock").map(Path::new), Some(port), &plugins, mux.as_deref()).unwrap_or_else(|e| fail(e));
    // SAFETY: no thread exists yet, so the child may allocate; it never returns into the proxy's code.
    match unsafe { nix::unistd::fork() }? {
        nix::unistd::ForkResult::Child => {
            let _ = nix::unistd::setpgid(nix::unistd::Pid::from_raw(0), nix::unistd::Pid::from_raw(0));
            // A group not yet in front would be stopped by its own tcsetpgrp; with no terminal (a test) there is nothing to take.
            // SAFETY: setting dispositions installs no handler.
            let _ = unsafe { signal(Signal::SIGTTOU, SigHandler::SigIgn) };
            let _ = nix::unistd::tcsetpgrp(std::io::stdin(), nix::unistd::getpgrp());
            let _ = unsafe { signal(Signal::SIGTTOU, SigHandler::SigDfl) };
            let e = become_pane(cmd, Some(&profile), &data);
            let _ = writeln!(std::io::stderr(), "nerd: {e}");
            // SAFETY: ends the child without running the parent's exit handlers.
            unsafe { nix::libc::_exit(1) }
        }
        nix::unistd::ForkResult::Parent { child } => {
            CHILD.store(child.as_raw(), Ordering::Relaxed);
            // Ctrl+C and the job-control keys are the program's: none of them may stop its proxy.
            // SAFETY: SigIgn installs no handler; pass_on only calls kill.
            for s in [Signal::SIGINT, Signal::SIGQUIT, Signal::SIGTSTP, Signal::SIGTTIN, Signal::SIGTTOU, Signal::SIGPIPE] {
                let _ = unsafe { signal(s, SigHandler::SigIgn) };
            }
            for s in [Signal::SIGHUP, Signal::SIGTERM] {
                let _ = unsafe { sigaction(s, &SigAction::new(SigHandler::Handler(pass_on), SaFlags::SA_RESTART, SigSet::empty())) };
            }
            crate::proxy::run(child, net, listeners, Some(pane))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder outside the temp trees a "this folder only" pane may write: the build's own target folder.
    fn scratch(name: &str) -> PathBuf {
        let d = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/target")).join(format!("nt-s5-{name}-{}", std::process::id()));
        let real = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(!["/private/tmp", "/private/var/folders"].iter().any(|t| real.starts_with(t)), "the isolation tests need the checkout outside the temp folders a pane may write, not in {}", real.display());
        let _ = std::fs::remove_dir_all(&d);
        for sub in ["home/.claude/hooks", "home/.claude/projects", "home/.claude/skills", "home/.codex", "home/.copilot", "home/.gemini/tmp", "home/.qwen/projects", "home/.ssh", "home/Library/Caches", "home/Library/LaunchAgents", "home/.config/git", "state", "work"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("home/.ssh/id"), "secret").unwrap();
        d.canonicalize().unwrap()
    }

    fn places(d: &Path) -> Places {
        let home = d.join("home");
        Places {
            root: d.join("state"),
            tmp: d.join("tmp"),
            exe: d.join("nerd"),
            // session-env and Codex's databases stand for a manifest that still lists what the profile denies after the data allows.
            data: vec![home.join(".claude/projects"), home.join(".copilot/session-store.db*"), home.join(".codex/*.sqlite*"), home.join(".claude/tasks"), home.join(".claude/session-env"), home.join(".gemini/tmp"), home.join(".qwen/projects")],
            roots: vec![home.join(".claude.json"), home.join(".claude"), home.join(".codex.json"), home.join(".codex")],
            hook_files: vec![home.join(".claude/settings.json")],
            hook_dirs: vec![home.join(".claude/hooks")],
            terminal_dirs: vec![],
            terminal_files: vec![],
            run: d.join("run"),
            agent: Some(d.join("agent/s.sock")),
            nerd: vec![],
            esock: None,
            outer: vec![],
            mux: Some(d.join("tmp/nm2")),
            home,
        }
    }

    /// `script` under `profile` through sandbox-exec, its exit code; None when Seatbelt cannot be applied from here.
    fn sandboxed(profile: &str, script: &str) -> Option<i32> {
        let out = std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", profile, "/bin/sh", "-c", script]).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("sandbox_apply") {
            println!("skipped: this test process already runs under Seatbelt: {err}");
            return None;
        }
        Some(out.status.code().unwrap_or(-1))
    }

    #[test]
    fn the_wrapper_is_told_only_the_plugins_the_server_let_in() {
        crate::session::tests::with_temp_state_dir("wrap-plugins", || {
            let put = |n: &str| {
                let d = crate::paths::state_root().join("plugins").join(n);
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("plugin.json"), serde_json::json!({ "name": n, "title": n, "agent": { "names": [n] } }).to_string()).unwrap();
            };
            put("kept");
            crate::agents::reload();
            put("planted");
            let iso = Isolation { files: Files::Folder, network: Network::None };
            let argv = wrap(1, &["/bin/sh".into()], Path::new("/tmp"), &iso, &mut Vec::new()).unwrap();
            let at = argv.iter().position(|a| a == "--plugins").expect("named");
            assert_eq!(argv[at + 1], "kept", "{argv:?}");
            crate::agents::reload();
        });
    }

    #[test]
    fn terminal_configs_the_environment_moved_are_not_writable_either() {
        crate::config::tests::with_temp_home(|| {
            let home = crate::paths::home().unwrap();
            crate::presets::set_env("XDG_CONFIG_HOME", home.join("xdg"));
            crate::presets::set_env("KITTY_CONFIG_DIRECTORY", home.join("k"));
            crate::presets::set_env("WEZTERM_CONFIG_FILE", home.join("w.lua"));
            let p = Places::here(&BTreeSet::new(), None).unwrap();
            let s = text(&p, &Files::Folder, &Network::None, &home.join("work"), &home.join("m.sock"), None).unwrap();
            let rule = |kind: &str, sub: &str| format!("({kind} {})", quote(&canon(&home.join(sub))).unwrap());
            for d in ["xdg/ghostty", "k", "xdg/wezterm", ".config/kitty"] {
                assert!(s.contains(&rule("subpath", d)), "{d}: {s}");
            }
            assert!(s.contains(&rule("literal", "w.lua")), "{s}");
            assert_eq!(s.matches(&rule("subpath", ".config/wezterm")).count(), 1, "a place already denied is not repeated");
        });
    }

    #[test]
    fn the_profile_text_for_each_combination() {
        let d = Path::new("/Users/u/x");
        let p = Places {
            home: "/Users/u".into(),
            root: "/Users/u/Library/Application Support/nerd".into(),
            tmp: "/private/var/folders/ab/T".into(),
            exe: "/Users/u/.local/bin/nerd".into(),
            data: vec!["/Users/u/.claude/projects".into(), "/Users/u/.codex/*.sqlite*".into()],
            roots: vec!["/Users/u/.claude.json".into(), "/Users/u/.claude".into()],
            hook_files: vec!["/Users/u/.claude/settings.json".into()],
            hook_dirs: vec!["/Users/u/.claude/hooks".into()],
            terminal_dirs: vec![],
            terminal_files: vec![],
            run: "/private/var/run".into(),
            agent: Some("/Users/u/.1p/agent.sock".into()),
            nerd: vec![],
            esock: None,
            outer: vec!["/k/kitty.sock".into()],
            mux: Some("/private/var/folders/ab/T/nm7".into()),
        };
        let m = Path::new("/Users/u/Library/Application Support/nerd/nerd.msock");
        let t = |f: Files, n: Network, port| text(&p, &f, &n, d, m, port).unwrap();
        let above = ["/", "/Users", "/Users/u", "/Users/u/.1p", "/Users/u/.asdf", "/Users/u/.bun", "/Users/u/.cargo", "/Users/u/.claude", "/Users/u/.codex", "/Users/u/.config", "/Users/u/.deno", "/Users/u/.gemini"]
            .into_iter()
            .chain(["/Users/u/.gemini/tmp", "/Users/u/.local", "/Users/u/.local/bin", "/Users/u/.local/share", "/Users/u/.local/share/opencode", "/Users/u/.pyenv", "/Users/u/.rbenv", "/Users/u/.rustup", "/Users/u/.volta", "/Users/u/Library"])
            .chain(["/Users/u/Library/Application Support", "/Users/u/Library/Application Support/iTerm2", "/Users/u/Library/Caches", "/Users/u/go", "/Users/u/go/pkg"])
            .chain(["/private", "/private/tmp", "/private/var", "/private/var/folders", "/private/var/folders/ab", "/private/var/folders/ab/T"])
            .map(|a| format!("(literal \"{a}\")"))
            .collect::<Vec<_>>()
            .join(" ");
        let parents = ["\\.[^/]+", "\\.[^/]+/projects", "\\.[^/]+/projects/[^/]+", "\\.codex", "\\.qwen", "\\.qwen/projects", "\\.qwen/projects/[^/]+"].map(|r| format!("(regex #\"^/Users/u/{r}$\")")).join(" ");
        let folder = &format!(
            "(deny file-write*)\n(allow file-write* (subpath \"/Users/u/x\") (subpath \"/private/var/folders/ab/T\") (subpath \"/private/tmp\") (subpath \"/private/var/folders\") (subpath \"/Users/u/Library/Caches\") (regex #\"^/dev/\"))\n\
             (deny file-write* (subpath \"/Users/u/.claude.json\") (subpath \"/Users/u/.claude\"))\n\
             (allow file-write* (subpath \"/Users/u/.claude/projects\") (regex #\"^/Users/u/\\.codex/[^/]*\\.sqlite[^/]*$\"))\n\
             (deny file-write* (subpath \"/Users/u/Library/Application Support/nerd\") (subpath \"/private/var/folders/ab/T/podman\") (subpath \"/Users/u/.config/git\") (subpath \"/Users/u/.config/fish\") (subpath \"/Users/u/Library/LaunchAgents\") (subpath \"/Users/u/Applications\") (subpath \"/Users/u/.ssh\") (subpath \"/Users/u/.aws\") (subpath \"/Users/u/.gnupg\") (subpath \"/Users/u/.docker\") (subpath \"/Users/u/.kube\") (subpath \"/Users/u/.azure\") (subpath \"/Users/u/.config/gh\") (subpath \"/Users/u/.config/gcloud\") (subpath \"/Users/u/.cargo/bin\") (subpath \"/Users/u/.local/bin\") (subpath \"/Users/u/.local/.cargo\") \
             (subpath \"/Users/u/.cargo/registry\") (subpath \"/Users/u/.cargo/git\") (subpath \"/Users/u/.rustup/toolchains\") \
             (subpath \"/Users/u/.local/share/claude\") (subpath \"/Users/u/.local/share/uv\") (subpath \"/Users/u/.local/lib\") (subpath \"/Users/u/Library/Python\") \
             (subpath \"/Users/u/.vim\") (subpath \"/Users/u/.config/nvim\") (subpath \"/Users/u/.config/tmux\") (subpath \"/Users/u/.emacs.d\") (subpath \"/Users/u/Library/Preferences\") (subpath \"/Users/u/.pyenv/shims\") (subpath \"/Users/u/.rbenv/shims\") (subpath \"/Users/u/.nvm\") (subpath \"/Users/u/.bun/bin\") (subpath \"/Users/u/go/bin\") (subpath \"/Users/u/.volta/bin\") (subpath \"/Users/u/.deno/bin\") (subpath \"/Users/u/.asdf/shims\") (subpath \"/Users/u/.local/share/nvim\") \
             (subpath \"/Users/u/Library/Caches/pnpm\") (subpath \"/Users/u/Library/Caches/uv\") (subpath \"/Users/u/Library/Caches/deno\") (subpath \"/Users/u/Library/Caches/go-build\") (subpath \"/Users/u/Library/Caches/ms-playwright\") (subpath \"/Users/u/Library/Caches/pypoetry\") (subpath \"/Users/u/Library/Caches/Yarn\") (subpath \"/Users/u/Library/Caches/node-gyp\") \
             (subpath \"/Users/u/Library/Caches/pip\") (subpath \"/Users/u/Library/Caches/Cypress\") (subpath \"/Users/u/Library/Caches/org.swift.swiftpm\") (subpath \"/Users/u/Library/Caches/copilot\") (subpath \"/Users/u/go/pkg/mod\") \
             (subpath \"/Users/u/Library/Caches/com.apple.python\") (subpath \"/Users/u/Library/Caches/Homebrew\") (subpath \"/Users/u/Library/Caches/ccache\") (subpath \"/Users/u/Library/Caches/Mozilla.sccache\") (subpath \"/Users/u/Library/Caches/esbuild\") \
             (subpath \"/Users/u/Library/Caches/bazelisk\") (subpath \"/Users/u/Library/Caches/Coursier\") \
             (subpath \"/Users/u/.homebrew\") (subpath \"/Users/u/.config/homebrew\") \
             (subpath \"/Users/u/.claude/shell-snapshots\") (subpath \"/Users/u/.claude/session-env\") (subpath \"/Users/u/.codex/shell_snapshots\") (subpath \"/Users/u/.codex/tmp\") (subpath \"/Users/u/.codex/.tmp\") (subpath \"/Users/u/.gemini/tmp/bin\") (subpath \"/Users/u/.gemini/history\") (subpath \"/Users/u/.local/share/opencode/snapshot\") (subpath \"/Users/u/.claude/tasks\") \
             (subpath \"/Users/u/.config/ghostty\") (subpath \"/Users/u/Library/Application Support/com.mitchellh.ghostty\") (subpath \"/Users/u/.config/kitty\") (subpath \"/Users/u/.config/wezterm\") (subpath \"/Users/u/Library/Application Support/iTerm2/DynamicProfiles\") (subpath \"/Users/u/.claude/hooks\") \
             (literal \"/Users/u/.local/bin/nerd\") (literal \"/Users/u/.zshrc\") (literal \"/Users/u/.zprofile\") (literal \"/Users/u/.zshenv\") (literal \"/Users/u/.zlogin\") (literal \"/Users/u/.zlogout\") (literal \"/Users/u/.bashrc\") (literal \"/Users/u/.bash_profile\") (literal \"/Users/u/.bash_login\") (literal \"/Users/u/.bash_logout\") (literal \"/Users/u/.profile\") (literal \"/Users/u/.gitconfig\") (literal \"/Users/u/.netrc\") (literal \"/Users/u/.npmrc\") (literal \"/Users/u/.cargo/config.toml\") (literal \"/Users/u/.cargo/config\") (literal \"/Users/u/rust-toolchain\") (literal \"/Users/u/rust-toolchain.toml\") (literal \"/Users/u/Cargo.toml\") (literal \"/Users/u/.local/rust-toolchain\") (literal \"/Users/u/.local/rust-toolchain.toml\") (literal \"/Users/u/.local/Cargo.toml\") (literal \"/Users/u/go.work\") (literal \"/Users/u/package.json\") (literal \"/Users/u/CLAUDE.md\") (literal \"/Users/u/CLAUDE.local.md\") (literal \"/Users/u/AGENTS.md\") \
             (literal \"/Users/u/.cargo/env\") (literal \"/Users/u/.cargo/env.fish\") (literal \"/Users/u/.cargo/env.nu\") (literal \"/Users/u/.cargo/env.tcsh\") (literal \"/Users/u/.cargo/env.xsh\") (literal \"/Users/u/.cargo/env.ps1\") (literal \"/Users/u/.cargo/credentials.toml\") (literal \"/Users/u/.cargo/credentials\") (literal \"/Users/u/.rustup/settings.toml\") (literal \"/Users/u/.vimrc\") (literal \"/Users/u/.tmux.conf\") (literal \"/Users/u/.emacs\") (literal \"/Users/u/.wezterm.lua\") (literal \"/Users/u/.claude/settings.json\") (literal \"/Users/u/.1p/agent.sock\") \
             (regex #\"^/private/tmp/nerd-[0-9]+(/|$)\") (regex #\"^/private/tmp/cc-socks\") (regex #\"^/private/var/folders/ab/T/cc-socks\") (regex #\"^/Users/u/\\.[^/]+/projects/[^/]+/memory(/|$)\") (regex #\"^/Users/u/\\.codex/[^/]*\\.sqlite\") (regex #\"^/Users/u/\\.qwen/projects/[^/]+/workflows(/|$)\"))\n\
             (deny file-write-unlink {above} {parents})\n\
             (deny file-write-create {above})\n\
             (deny file-write-create (require-all (vnode-type SYMLINK) (require-any {parents})))\n\
             (deny file-write* (regex #\"^/private/tmp/tmux-[0-9]+(/|$)\") (regex #\"^/private/tmp/zellij-[0-9]+(/|$)\") (regex #\"^/private/tmp/u?screens(/|$)\") \
             (regex #\"^/private/var/folders/ab/T/zellij-[0-9]+(/|$)\") (regex #\"^/private/var/folders/ab/T/\\.screen(/|$)\") (regex #\"^/private/var/folders/ab/T/nm[0-9]+(/|$)\") \
             (regex #\"^/private/tmp/codex-daemon-[0-9]+(/|$)\") (regex #\"^/private/var/folders/ab/T/codex-daemon-[0-9]+(/|$)\") (regex #\"^/private/tmp/codex-rc-[^/]+(/|$)\") (regex #\"^/private/var/folders/ab/T/codex-rc-[^/]+(/|$)\") (subpath \"/k/kitty.sock\") \
             (subpath \"/Users/u/.local/share/wezterm\") (subpath \"/Users/u/Library/Application Support/iTerm2\") (subpath \"/Users/u/.screen\"))\n\
             (allow file-write* (subpath \"/private/var/folders/ab/T/nm7\"))\n\
             (deny file-read-data (subpath \"/Users/u/.ssh\") (subpath \"/Users/u/.aws\") (subpath \"/Users/u/.gnupg\") (subpath \"/Users/u/.netrc\") (subpath \"/Users/u/.docker\") (subpath \"/Users/u/.kube\") (subpath \"/Users/u/.azure\") (subpath \"/Users/u/.config/gh\") (subpath \"/Users/u/.config/gcloud\") (subpath \"/Users/u/Library/Mail\") (subpath \"/Users/u/Library/Messages\") (subpath \"/Users/u/Library/Cookies\") (subpath \"/Users/u/Library/Application Support/nerd\"))\n"
        );
        let head = "(version 1)\n(allow default)\n(deny lsopen)\n(deny job-creation)\n(deny appleevent-send)\n(deny user-preference-write)\n\
             (deny mach-lookup (xpc-service-name \"com.apple.automator.xpc.runner\") (xpc-service-name \"com.apple.WorkflowKit.BackgroundShortcutRunner\") \
             (xpc-service-name \"com.apple.WorkflowKit.MacHelper\") (xpc-service-name \"com.apple.foundation.UserScriptService\") \
             (global-name \"com.apple.siri.VoiceShortcuts.xpc\") (global-name \"com.apple.shortcuts.systemshortcutservice.runner\") (global-name \"com.apple.siriactionsd.xpc\"))\n";
        let msock = "(allow network-outbound (literal \"/Users/u/Library/Application Support/nerd/nerd.msock\"))\n";
        let closed = |local: &str| format!("(deny network*)\n(allow network-bind network-inbound (local unix-socket))\n{msock}(allow network-outbound (remote ip \"localhost:{local}\"))\n");
        let known_head = "(regex #\"^/private/tmp/cc-socks\") (regex #\"^/private/var/folders/ab/T/cc-socks\") (regex #\"^/private/var/run/com\\.apple\\.launchd\\.[^/]+/Listeners$\")";
        let known_tail = " (literal \"/private/var/run/docker.sock\") (literal \"/Users/u/.1p/agent.sock\") (subpath \"/Users/u/Library/Application Support/nerd\") (subpath \"/Users/u/.codex\") (subpath \"/private/var/folders/ab/T/podman\") \
                 (subpath \"/Users/u/.ssh\") (subpath \"/Users/u/.gnupg\") (subpath \"/Users/u/.cache/git/credential\") (subpath \"/Users/u/.git-credential-cache\") (subpath \"/Users/u/.docker\") (subpath \"/Users/u/Library/Containers/com.docker.docker\") (subpath \"/Users/u/.colima\") (subpath \"/Users/u/.orbstack\") (subpath \"/Users/u/.rd\") (subpath \"/Users/u/.lima\") \
                 (subpath \"/Users/u/Library/Application Support/rancher-desktop\") (subpath \"/Users/u/.local/share/containers/podman\") (subpath \"/Users/u/Library/Group Containers/2BUA8C4S2C.com.1password/t\") \
                 (subpath \"/Users/u/Library/Containers/com.maxgoedjen.Secretive.SecretAgent\") (subpath \"/Users/u/.local/share/wezterm\") (subpath \"/Users/u/Library/Application Support/iTerm2\") \
                 (subpath \"/Users/u/.screen\")";
        // The pane's folder, when it holds no HOME and no temp folder: its sockets reached, its folders moved; else neither.
        let open_tail = |cwd: &str| {
            let (keep, allow) = match cwd {
                "" => (String::new(), String::new()),
                c => (format!(" (require-not (subpath \"{c}\"))"), format!("(allow network-outbound (subpath \"{c}\"))\n")),
            };
            format!(
                "(deny file-write-unlink (require-all (vnode-type SOCKET){keep} (require-not (subpath \"/private/var/folders/ab/T/nm7\"))))\n\
                 (deny file-write-unlink (require-all (vnode-type SOCKET) (require-any {known_head}{known_tail})))\n\
                 (deny file-write-unlink (require-all (vnode-type DIRECTORY) (require-any (regex #\"^/private/tmp/[^/]+$\") (require-all (regex #\"^/private/var/folders/ab/T/[^/]+$\") (require-not (regex #\"^/private/var/folders/ab/T/tmp\\.[A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9]$\")))){keep} (require-not (subpath \"/private/var/folders/ab/T/nm7\"))))\n\
                 (deny network-outbound (remote unix-socket))\n{allow}\
                 (deny network-outbound {known_head} \
                 (regex #\"^/private/tmp/tmux-[0-9]+(/|$)\") (regex #\"^/private/tmp/zellij-[0-9]+(/|$)\") (regex #\"^/private/tmp/u?screens(/|$)\") \
                 (regex #\"^/private/var/folders/ab/T/zellij-[0-9]+(/|$)\") (regex #\"^/private/var/folders/ab/T/\\.screen(/|$)\") (regex #\"^/private/var/folders/ab/T/nm[0-9]+(/|$)\") \
                 (regex #\"^/private/tmp/codex-daemon-[0-9]+(/|$)\") (regex #\"^/private/var/folders/ab/T/codex-daemon-[0-9]+(/|$)\") (regex #\"^/private/tmp/codex-rc-[^/]+(/|$)\") (regex #\"^/private/var/folders/ab/T/codex-rc-[^/]+(/|$)\") (subpath \"/k/kitty.sock\")\
                 {known_tail})\n\
                 (allow network-outbound (literal \"/Users/u/Library/Application Support/nerd/nerd.msock\") (literal \"/private/var/run/mDNSResponder\") (literal \"/private/var/run/syslog\"))\n\
                 (allow network-outbound (subpath \"/private/var/folders/ab/T/nm7\"))\n"
            )
        };
        assert_eq!(t(Files::Folder, Network::Open, None), format!("{head}{folder}{}", open_tail("/Users/u/x")));
        for (cwd, what) in [("/Users/u", "HOME"), ("/Users", "a folder above HOME"), ("/private/tmp", "a temp folder"), ("/private/var/folders/ab", "a folder above $TMPDIR"), ("/", "/")] {
            assert!(text(&p, &Files::Folder, &Network::Open, Path::new(cwd), m, None).unwrap().ends_with(&open_tail("")), "the folder is {what}");
        }
        assert!(text(&p, &Files::Folder, &Network::Open, Path::new("/private/tmp/w"), m, None).unwrap().ends_with(&open_tail("/private/tmp/w")), "a folder inside a temp folder is the pane's own");
        assert_eq!(t(Files::Folder, Network::None, None), format!("{head}{folder}{}", closed("*")));
        let dots = "(deny file-write* (regex #\"^/Users/u/\\.[^/]\") (subpath \"/Users/u/Library\") (subpath \"/Users/u/bin\"))\n\
             (allow file-write* (subpath \"/private/var/folders/ab/T\") (subpath \"/private/tmp\") (subpath \"/private/var/folders\") (subpath \"/Users/u/Library/Caches\"))\n";
        let at_home = folder.replacen("(subpath \"/Users/u/x\")", "(subpath \"/Users/u\")", 1).replacen("(regex #\"^/dev/\"))\n", &format!("(regex #\"^/dev/\"))\n{dots}"), 1);
        assert_eq!(text(&p, &Files::Folder, &Network::None, Path::new("/Users/u"), m, None).unwrap(), format!("{head}{at_home}{}", closed("*")), "the folder is HOME");
        assert!(text(&p, &Files::Folder, &Network::None, Path::new("/"), m, None).unwrap().contains(dots), "the folder holds HOME");
        assert_eq!(t(Files::Folder, Network::Providers(vec!["claude".into()]), Some(4100)), format!("{head}{folder}{}", closed("4100")));
        assert_eq!(t(Files::Everything, Network::None, None), format!("{head}{}", closed("*")));
        assert_eq!(t(Files::Everything, Network::Providers(vec!["claude".into()]), Some(4100)), format!("{head}{}", closed("4100")));
        assert_eq!(t(Files::Account("scout".into()), Network::None, None), format!("{head}{}", closed("*")), "the account confines its files");
        assert!(text(&p, &Files::Folder, &Network::Providers(vec!["claude".into()]), d, m, None).is_err(), "no proxy port, no profile");
        assert!(text(&p, &Files::Folder, &Network::None, Path::new("/a\"b"), m, None).is_err(), "a path that cannot be quoted");
    }

    #[test]
    fn every_profile_compiles() {
        let d = scratch("compiles");
        for (f, n) in [(Files::Folder, Network::Open), (Files::Folder, Network::None), (Files::Folder, Network::Providers(Vec::new())), (Files::Everything, Network::None), (Files::Everything, Network::Providers(Vec::new()))] {
            let profile = text(&places(&d), &f, &n, &d.join("work"), Path::new("/tmp/none.msock"), Some(9)).unwrap();
            let Some(rc) = sandboxed(&profile, "exit 0") else { return };
            assert_eq!(rc, 0, "a misspelt operation exits 65: {f:?} {n:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_split_inherits_the_isolation_of_its_pane() {
        use crate::app::{App, Pane, Space, Tab};
        use crate::layout::Layout;
        let mut app = App::new(crate::config::Config::default());
        let (pty, _) = crate::pty::Pty::fake(1, std::fs::File::create("/dev/null").unwrap());
        let folder = Isolation { files: Files::Folder, network: Network::None };
        let mut pane = Pane::new(1, crate::term::Term::new(80, 24, 100), pty, "/".into(), vec!["/bin/zsh".into()]);
        pane.isolation = folder.clone();
        let tab_default = Isolation { files: Files::Everything, network: Network::None };
        let space_default = Isolation { files: Files::Folder, network: Network::Open };
        app.spaces.push(Space {
            name: None,
            cwd: "/".into(),
            tabs: vec![
                Tab { name: None, layout: Layout::new(1), panes: [(1, pane)].into(), isolation_new: Some(tab_default.clone()) },
                Tab { name: None, layout: Layout::new(9), panes: Default::default(), isolation_new: None },
            ],
            active_tab: 0,
            isolation_new: Some(space_default.clone()),
            files: Default::default(),
        });
        assert_eq!(app.isolation_for_new(0, Some(0), Some(1)), folder, "the pane split from");
        assert_eq!(app.isolation_for_new(0, Some(0), Some(99)), tab_default, "a pane that is gone: the tab's");
        assert_eq!(app.isolation_for_new(0, Some(1), None), space_default, "a tab with none: the space's");
        assert_eq!(app.isolation_for_new(0, None, None), space_default);
        assert_eq!(app.isolation_for_new(5, None, None), Isolation::default(), "no such space: open");
    }

    #[test]
    fn a_pane_started_again_goes_through_wrap_with_its_isolation() {
        use crate::app::{App, Pane, Space, Tab};
        crate::session::tests::with_temp_state_dir("respawn", || {
            let mut app = App::new(crate::config::Config::default());
            let (pty, _) = crate::pty::Pty::fake(1, std::fs::File::create("/dev/null").unwrap());
            let mut pane = Pane::new(1, crate::term::Term::new(80, 24, 100), pty, "/".into(), vec!["/bin/zsh".into()]);
            pane.isolation = Isolation { files: Files::Folder, network: Network::Providers(vec!["no-such-agent".into()]) };
            let tab = Tab { name: None, layout: crate::layout::Layout::new(1), panes: [(1, pane)].into(), isolation_new: None };
            app.spaces.push(Space { name: None, cwd: "/".into(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
            assert!(!app.restart_pane(1), "its shell is refused, never started unwrapped");
            let log = std::fs::read_to_string(crate::session::state_dir().join("daemon.log")).unwrap();
            assert!(log.contains("the shell would not start again: no-such-agent names no hosts"), "{log}");
            assert_eq!(app.notice.as_deref(), Some("pane 1: the shell would not start again: no-such-agent names no hosts"));
        });
    }

    #[test]
    fn panes_whose_saved_provider_is_gone_are_not_restored_and_the_notice_names_them() {
        use crate::app::{App, Pane, Space, Tab};
        crate::session::tests::with_temp_state_dir("restore-gone", || {
            let mut app = App::new(crate::config::Config::default());
            let pane = |id, iso: &[&str], label: Option<&str>| {
                let (pty, _) = crate::pty::Pty::fake(id, std::fs::File::create("/dev/null").unwrap());
                let mut p = Pane::new(id, crate::term::Term::new(80, 24, 100), pty, "/".into(), vec!["/bin/zsh".into()]);
                p.isolation = Isolation { files: Files::Folder, network: Network::Providers(iso.iter().map(|s| s.to_string()).collect()) };
                p.label = label.map(Into::into);
                p
            };
            let mut layout = crate::layout::Layout::new(1);
            layout.split(crate::layout::Dir::Horizontal, 2);
            let tab = Tab { name: None, layout, panes: [(1, pane(1, &["pi/xyz"], Some("reader"))), (2, pane(2, &["pi/deepseek", "nobody"], None))].into(), isolation_new: None };
            app.spaces.push(Space { name: None, cwd: "/".into(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
            crate::session::save(&app.snapshot()).unwrap();
            let mut again = App::new(crate::config::Config::default());
            again.restore();
            let notice = again.notice.unwrap_or_default();
            assert!(notice.starts_with("2 panes not restored: ") && notice.contains("reader: pi has no provider xyz any more") && notice.contains("pane 2: nobody names no hosts"), "{notice}");
            assert_eq!(again.spaces.iter().flat_map(|s| &s.tabs).map(|t| t.panes.len()).sum::<usize>(), 0, "nothing started in their place");
        });
    }

    #[test]
    fn a_chosen_provider_opens_only_its_hosts_and_a_gone_one_nothing() {
        use crate::agents::{AgentNetwork, Network::Internet};
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let fixture = |a: &str| match a {
            "fake" => AgentNetwork { net: Internet { hosts: s(&["a.dev", "b.dev", "c.dev"]), ports: vec![443] }, providers: vec![("alpha".into(), s(&["a.dev"])), ("beta".into(), s(&["b.dev", "c.dev"]))] },
            "plain" => AgentNetwork { net: Internet { hosts: s(&["p.dev"]), ports: vec![443] }, providers: Vec::new() },
            _ => AgentNetwork::default(),
        };
        let r = |e: &[&str]| resolve(&s(e), fixture).map(|n| n.hosts);
        assert_eq!(r(&["fake/alpha"]), Ok(s(&["a.dev"])));
        assert_eq!(r(&["fake/beta", "fake/alpha"]), Ok(s(&["a.dev", "b.dev", "c.dev"])));
        assert_eq!(r(&["fake"]), Ok(s(&["a.dev", "b.dev", "c.dev"])), "the agent alone: all its providers");
        assert_eq!(r(&["fake/alpha", "fake"]), Ok(s(&["a.dev", "b.dev", "c.dev"])), "the agent beside a group: all");
        assert_eq!(r(&["fake/alpha", "fake/alpha"]), Ok(s(&["a.dev"])), "duplicates are harmless");
        assert_eq!(r(&["plain", "fake/alpha"]), Ok(s(&["a.dev", "p.dev"])));
        assert_eq!(r(&["fake/gone"]), Err("fake has no provider gone any more".into()), "never the whole agent");
        assert_eq!(r(&["fake/alpha", "fake/gone"]), Err("fake has no provider gone any more".into()));
        assert_eq!(r(&["plain/x"]), Err("plain has no providers to choose from".into()));
        assert_eq!(r(&["nobody/x"]), Err("nobody names no hosts".into()));
        assert_eq!(r(&["fake/"]), Err("\"fake/\" is not an agent or an agent/provider".into()));
        assert_eq!(r(&["fake/a/b"]), Err("\"fake/a/b\" is not an agent or an agent/provider".into()));
        assert_eq!(r(&[]), Err("no provider is chosen".into()));
    }

    #[test]
    fn pis_saved_choices_resolve_through_its_manifest() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(providers_net(&s(&["pi"])).unwrap().hosts.len(), 48, "an old saved pi is every provider");
        assert_eq!(providers_net(&s(&["pi/deepseek"])).unwrap().hosts, ["api.deepseek.com"]);
        assert_eq!(providers_net(&s(&["pi/openai-codex"])).unwrap().hosts, ["auth.openai.com", "chatgpt.com"]);
        assert_eq!(providers_net(&s(&["pi/xyz"])).unwrap_err(), "pi has no provider xyz any more");
    }

    #[test]
    fn providers_naming_different_ports_cannot_share_a_pane() {
        use crate::agents::Network::Internet;
        let net = |h: &str, p: &[u16]| Internet { hosts: vec![h.into()], ports: p.to_vec() };
        let got = merge([("a", net("x.com", &[443])), ("b", net("y.com", &[443])), ("c", net("x.com", &[443]))].into_iter()).unwrap();
        assert_eq!((got.hosts, got.ports), (vec!["x.com".to_string(), "y.com".into()], vec![443]));
        let e = merge([("a", net("x.com", &[443])), ("local", net("127.0.0.1", &[11434]))].into_iter()).unwrap_err();
        assert_eq!(e, "a and local name different ports; choose them in separate panes");
        assert_eq!(merge([("a", net("x.com", &[443])), ("b", crate::agents::Network::None)].into_iter()).unwrap_err(), "b names no hosts");
        assert_eq!(merge(std::iter::empty()).unwrap_err(), "no provider is chosen");
    }

    #[test]
    fn an_open_pane_is_not_wrapped() {
        let argv = vec!["/bin/zsh".to_string(), "-l".into()];
        let mut env = vec![("NERD_STATE".to_string(), "/s".to_string())];
        assert_eq!(wrap(3, &argv, Path::new("/w"), &Isolation::default(), &mut env).unwrap(), argv);
        assert_eq!(env, [("NERD_STATE".to_string(), "/s".to_string())], "an open pane keeps its environment");
    }

    #[test]
    fn a_wrapped_pane_has_no_nerd_state() {
        crate::session::tests::with_temp_state_dir("wrapped", || {
            let argv = vec!["/bin/zsh".to_string(), "-l".into()];
            let mut env = vec![("NERD_STATE".to_string(), "/s".to_string()), ("NERD_MSOCK".into(), "/m.sock".into()), ("NERD_MSOCK_UID".into(), "501".into())];
            let got = wrap(3, &argv, Path::new("/w"), &Isolation { files: Files::Folder, network: Network::None }, &mut env).unwrap();
            let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
            let sock = crate::session::socket_path().to_string_lossy().into_owned();
            let want: Vec<String> = [&exe, "--pane-exec", "--pane", "3", "--network", "none", "--files", "folder", "--cwd", "/w", "--msock", "/m.sock", "--msock-uid", "501", "--bin", &exe, "--sock", &sock].iter().map(|s| s.to_string()).collect();
            assert_eq!(got[..want.len()], want[..], "{got:?}");
            assert_eq!(got[got.len() - 3..], ["--", "/bin/zsh", "-l"], "{got:?}");
            assert!(!env.iter().any(|(k, _)| k == "NERD_STATE"), "{env:?}");
            assert!(env.contains(&("NERD_BIN".into(), exe)), "{env:?}");
            let mut env = Vec::new();
            let e = wrap(3, &argv, Path::new("/w"), &Isolation { files: Files::Everything, network: Network::Providers(vec!["claude".into(), "no-such-agent".into()]) }, &mut env).unwrap_err();
            assert_eq!(e.to_string(), "no-such-agent names no hosts");
            let e = wrap(3, &argv, Path::new("/w"), &Isolation { files: Files::Everything, network: Network::Providers(Vec::new()) }, &mut env).unwrap_err();
            assert_eq!(e.to_string(), "no provider is chosen");
            let got = wrap(3, &argv, Path::new("/w"), &Isolation { files: Files::Everything, network: Network::Providers(vec!["claude".into(), "pi".into(), "gemini".into()]) }, &mut env).unwrap();
            let hosts = got.windows(2).find(|w| w[0] == "--hosts").map(|w| w[1].clone()).unwrap_or_default();
            let net = crate::proxy::Net::parse(&hosts).unwrap();
            assert!(["api.anthropic.com", "accounts.google.com", "api.openai.com"].iter().all(|h| net.hosts.iter().filter(|n| n == h).count() == 1), "every chosen agent's hosts, each once: {hosts}");
            assert_eq!(net.ports, [443], "{hosts}");
            let got = wrap(3, &argv, Path::new("/w"), &Isolation { files: Files::Everything, network: Network::Providers(vec!["pi/deepseek".into()]) }, &mut env).unwrap();
            assert_eq!(got.windows(2).find(|w| w[0] == "--hosts").map(|w| w[1].as_str()), Some("api.deepseek.com;443"), "{got:?}");
            let e = wrap(3, &argv, Path::new("/w"), &Isolation { files: Files::Account("nobody-here".into()), network: Network::Open }, &mut env).unwrap_err();
            assert_eq!(e.to_string(), "nobody-here is not an admitted account");
        });
    }

    #[test]
    fn a_shared_dir_owned_by_another_or_not_0711_or_a_link_is_refused() {
        let base = PathBuf::from(format!("/tmp/nt-s5-{}-door", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let me = crate::policy::owner_uid();
        let dir = base.join("nerd-x");
        let (_l, sock) = open_door(&dir, me, "main.msock").unwrap();
        let m = std::fs::symlink_metadata(&dir).unwrap();
        assert_eq!((m.mode() & 0o7777, m.uid()), (0o711, me), "made 0711 and ours");
        assert_eq!(std::fs::symlink_metadata(&sock).unwrap().mode() & 0o777, 0o666, "every account may connect");
        let kept = base.join("kept");
        std::fs::write(&kept, "x").unwrap();
        std::os::unix::fs::symlink(&kept, dir.join("nerd")).unwrap();
        assert!(open_door(&dir, me, "main.msock").is_ok(), "nerd's own is taken again");
        assert!(std::fs::symlink_metadata(dir.join("nerd")).is_err() && kept.exists(), "a stale nerd link goes, what it points at stays");
        std::fs::write(dir.join("nerd"), "an earlier build").unwrap();
        assert!(open_door(&dir, me, "main.msock").is_ok());
        assert!(std::fs::symlink_metadata(dir.join("nerd")).is_err(), "a stale nerd copy goes");
        let e = open_door(&dir, me + 1, "main.msock").unwrap_err();
        assert!(e.to_string().ends_with(&format!("is not nerd's own (owner {me}, mode 711)")), "{e}");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_door(&dir, me, "main.msock").unwrap_err().to_string().contains("mode 755"));
        let link = base.join("nerd-link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o711)).unwrap();
        assert!(verify_dir(&dir, me).is_ok());
        assert!(verify_dir(&link, me).is_err(), "a link to nerd's own is still a link");
        assert_eq!(shared_dir_of(Path::new("/tmp/nerd-501/main.msock")), Some((Path::new("/tmp/nerd-501"), "501")));
        assert_eq!(shared_dir_of(Path::new("/Users/u/nerd.msock")), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_account_pane_starts_only_through_the_shared_door_of_a_server_at_the_default_root() {
        let _lock = crate::policy::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::session::tests::with_temp_state_dir("account", || {
            let before = crate::policy::current();
            crate::policy::replace(crate::policy::Policy { accounts: vec![crate::policy::Account { name: "scout".into(), uid: 502 }], ..Default::default() });
            let mut env = Vec::new();
            let e = wrap(3, &["/bin/zsh".into()], Path::new("/w"), &Isolation { files: Files::Account("scout".into()), network: Network::None }, &mut env).unwrap_err();
            crate::policy::replace((*before).clone());
            assert_eq!(e.to_string(), "other accounts need a server at the default state root");
            assert!(env.is_empty(), "nothing is started: {env:?}");
        });
    }

    #[test]
    fn an_account_pane_runs_only_a_copy_only_root_can_change_that_is_this_nerd() {
        let base = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/target")).join(format!("nt-s5-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("local/libexec");
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, at) = (base.join("exe"), dir.join("nerd"));
        std::fs::write(&exe, vec![7u8; 200_000]).unwrap();
        let me = crate::policy::owner_uid();
        let check = |owner| verify_root_copy(&at, &exe, owner, &base).map_err(|e| e.to_string());
        assert!(check(me).unwrap_err().ends_with("libexec/nerd is missing"));
        std::fs::write(&at, vec![7u8; 200_000]).unwrap();
        for (path, mode) in [(&base, 0o755), (&base.join("local"), 0o755), (&dir, 0o755), (&at, 0o755)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(check(me), Ok(()), "a matching copy, owned as asked (root in use; this user here)");
        assert!(check(0).unwrap_err().ends_with("libexec is not a folder only root can change"), "owned by this user, not root");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(check(me).unwrap_err().ends_with("is not a folder only root can change"), "a folder the group may write");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(base.join("local"), std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(check(me).unwrap_err().ends_with("/local is not a folder only root can change"), "a parent others may write: the folder could be renamed away");
        std::fs::set_permissions(base.join("local"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(check(me).unwrap_err().ends_with("nerd is not a file only root can change"), "a file others may write");
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut other = vec![7u8; 200_000];
        other[150_000] = 8;
        std::fs::write(&at, &other).unwrap();
        assert!(check(me).unwrap_err().ends_with("nerd is not the nerd that runs now"), "same length, one byte differs");
        std::fs::write(&at, vec![7u8; 10]).unwrap();
        assert!(check(me).unwrap_err().ends_with("is not the nerd that runs now"), "another length");
        std::fs::remove_file(&at).unwrap();
        std::os::unix::fs::symlink(&exe, &at).unwrap();
        assert!(check(me).unwrap_err().ends_with("is not a file only root can change"), "a link to this nerd is still a link");
        assert_eq!(verify_root_copy(Path::new("/usr/bin/true"), Path::new("/usr/bin/true"), 0, Path::new("/")).map_err(|e| e.to_string()), Ok(()), "root's own file, every folder up to / root's");
        assert!(verify_root_copy(&at, &exe, 0, Path::new("/")).is_err(), "a file under this user's folders");
        assert_eq!(
            install_commands(Path::new("/Users/u/.local/bin/nerd")),
            ["sudo install -d -o root -g wheel -m 755 \"/Library/Application Support/nerd/bin\"", "sudo install -o root -g wheel -m 755 /Users/u/.local/bin/nerd \"/Library/Application Support/nerd/bin/nerd\""]
        );
        for dir in Path::new(ROOT_COPY).ancestors().skip(3) {
            let m = std::fs::symlink_metadata(dir).unwrap();
            assert!(m.uid() == 0 && m.mode() & 0o022 == 0, "{} is root's and no one else may write it on every Mac", dir.display());
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_servers_own_sockets_are_closed_by_path_when_nerd_socket_puts_them_outside_the_state_root() {
        let d = scratch("own-sockets");
        let nerd: Vec<PathBuf> = ["sock", "psock", "xsock"].map(|e| d.join(format!("elsewhere/test.{e}"))).to_vec();
        let p = Places { nerd: nerd.clone(), ..places(&d) };
        let profile = text(&p, &Files::Folder, &Network::Open, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let deny = profile.lines().find(|l| l.starts_with("(deny network-outbound (regex")).expect("the folder pane's socket rule");
        for s in &nerd {
            assert!(deny.contains(&format!("(literal \"{}\")", s.display())), "{s:?} in {deny}");
        }
        assert!(!deny.contains(".msock"), "the message socket stays open: {deny}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_cannot_write_the_state_root_config_a_hook_file_or_zshrc() {
        let d = scratch("write");
        let profile = text(&places(&d), &Files::Folder, &Network::Open, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let try_ = |path: &str| sandboxed(&profile, &format!("echo x > '{}/{path}'", d.display()));
        let Some(ok) = try_("work/ok") else { return };
        assert_eq!(ok, 0, "its own folder");
        assert_eq!(try_("home/.claude/projects/session"), Some(0), "an agent's session folder");
        assert_ne!(try_("home/.claude/session"), Some(0), "the rest of its own folder");
        // Where previews are converted: a pane that could write there would swap what sips wrote.
        for dir in ["state/preview", "state/instances/2/preview"] {
            std::fs::create_dir_all(d.join(dir)).unwrap();
        }
        for no in ["state/config.json", "state/preview/0.png", "state/instances/2/preview/0.png", "home/.claude/settings.json", "home/.claude/hooks/x", "home/.zshrc", "home/x"] {
            assert_ne!(try_(no), Some(0), "{no}");
            assert!(!d.join(no).exists(), "{no}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_cannot_write_where_wezterm_iterm2_or_screen_keep_sockets_even_from_a_folder_around_them() {
        let d = scratch("mux-homes");
        for (cwd, no) in [("home/.local/share", "home/.local/share/wezterm/x"), ("home/Library/Application Support", "home/Library/Application Support/iTerm2/x"), ("home/.screen", "home/.screen/x")] {
            std::fs::create_dir_all(d.join(no).parent().unwrap()).unwrap();
            let profile = text(&places(&d), &Files::Folder, &Network::None, &d.join(cwd), Path::new("/tmp/none.msock"), None).unwrap();
            // A folder that is itself the socket folder is denied as a whole; one around it keeps the rest.
            let ok = if cwd == "home/.screen" { Some(0) } else { sandboxed(&profile, &format!("echo x > '{}/{cwd}/ok'", d.display())) };
            let Some(ok) = ok else { return };
            assert_eq!(ok, 0, "its own folder {cwd}");
            assert_ne!(sandboxed(&profile, &format!("echo x > '{}/{no}'", d.display())), Some(0), "{no}");
            assert!(!d.join(no).exists(), "{no}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_cannot_replace_a_linked_nerd_nor_what_it_points_at() {
        let d = scratch("brew");
        let (keg, link) = (d.join("work/Cellar/nerd/1/bin/nerd"), d.join("work/bin/nerd"));
        std::fs::create_dir_all(keg.parent().unwrap()).unwrap();
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::fs::write(&keg, "nerd").unwrap();
        std::os::unix::fs::symlink(&keg, &link).unwrap();
        let profile = text(&Places { exe: link.clone(), ..places(&d) }, &Files::Folder, &Network::None, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let Some(ok) = sandboxed(&profile, &format!("echo x > '{}/work/ok'", d.display())) else { return };
        assert_eq!(ok, 0, "its own folder");
        for (what, script) in [("through the link", format!("echo x > '{}'", link.display())), ("the link itself", format!("rm -f '{0}' && ln -s /bin/sh '{0}'", link.display()))] {
            assert_ne!(sandboxed(&profile, &script), Some(0), "{what}");
            assert_eq!(std::fs::read_link(&link).ok().as_ref(), Some(&keg), "{what}");
            assert_eq!(std::fs::read_to_string(&keg).unwrap(), "nerd", "{what}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_cannot_replace_a_linked_denied_place_a_linked_folder_above_one_nor_move_podmans_folder() {
        let d = scratch("links");
        let home = d.join("home");
        for (target, link) in [("ext/pnpm", "home/Library/Caches/pnpm"), ("home/src/go/bin", "")] {
            std::fs::create_dir_all(d.join(target)).unwrap();
            if !link.is_empty() {
                std::os::unix::fs::symlink(d.join(target), d.join(link)).unwrap();
            }
        }
        std::os::unix::fs::symlink(home.join("src/go"), home.join("go")).unwrap();
        std::fs::create_dir_all(d.join("tmp/podman")).unwrap();
        for (cwd, what, script) in [
            (d.join("work"), "a linked denied cache", "rm Library/Caches/pnpm && mkdir -p Library/Caches/pnpm && echo x > Library/Caches/pnpm/x"),
            (home.clone(), "a linked folder above a denied one", "rm go && mkdir -p go/bin && echo x > go/bin/x"),
            (d.join("work"), "podman's folder in the temp folder", "mv ../tmp/podman ../tmp/moved"),
        ] {
            let profile = text(&places(&d), &Files::Folder, &Network::None, &cwd, Path::new("/tmp/none.msock"), None).unwrap();
            let Some(rc) = sandboxed(&profile, &format!("cd '{}' && {script}", home.display())) else { return };
            assert_ne!(rc, 0, "{what}");
        }
        assert!(std::fs::symlink_metadata(home.join("Library/Caches/pnpm")).unwrap().is_symlink() && std::fs::symlink_metadata(home.join("go")).unwrap().is_symlink());
        assert!(d.join("tmp/podman").is_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_keeps_memory_and_workflows_in_a_linked_agent_folder() {
        for (name, linked) in [("stow", ".claude"), ("sync", ".claude/projects")] {
            let d = scratch(name);
            let home = d.join("home");
            for (dir, target) in [(linked, "dotfiles/claude"), (".qwen", "dotfiles/qwen")] {
                std::fs::remove_dir_all(home.join(dir)).unwrap();
                std::fs::create_dir_all(d.join(target).join(if dir == ".claude" || dir == ".qwen" { "projects/p" } else { "p" })).unwrap();
                std::os::unix::fs::symlink(d.join(target), home.join(dir)).unwrap();
            }
            let profile = text(&places(&d), &Files::Folder, &Network::None, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
            let run = |script: String| sandboxed(&profile, &script);
            let Some(rc) = run(format!("echo s > '{}'", home.join(".claude/projects/p/s.jsonl").display())) else { return };
            assert_eq!(rc, 0, "a session file, {linked} linked");
            for (what, script) in [
                ("memory", format!("mkdir -p '{0}' && echo x > '{0}/M'", home.join(".claude/projects/p/memory").display())),
                ("Qwen's workflows", format!("mkdir -p '{0}' && echo x > '{0}/x.js'", home.join(".qwen/projects/p/workflows").display())),
                ("the project folder", format!("mv '{}' '{}'", home.join(".claude/projects/p").display(), d.join("work/moved").display())),
            ] {
                assert_ne!(run(script), Some(0), "{what}, {linked} linked");
            }
            assert!(home.join(".claude/projects/p").is_dir());
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn folder_only_keeps_agents_settings_and_what_runs_later_even_when_the_folder_is_home() {
        let d = scratch("roots");
        let home = d.join("home");
        let door = PathBuf::from(format!("/tmp/nerd-{}", 4_000_000_000u32 + std::process::id() % 1000));
        for cwd in [d.join("work"), home.clone()] {
            let profile = text(&places(&d), &Files::Folder, &Network::None, &cwd, Path::new("/tmp/none.msock"), None).unwrap();
            let write = |path: &Path| sandboxed(&profile, &format!("mkdir -p \"$(dirname '{0}')\" 2>/dev/null; echo x > '{0}'", path.display()));
            let Some(rc) = write(&home.join(".claude/projects/session.jsonl")) else { return };
            assert_eq!(rc, 0, "a session folder, cwd {cwd:?}");
            assert_eq!(write(&home.join(".claude/projects/p/session.jsonl")), Some(0), "a project's sessions, beside its memory, cwd {cwd:?}");
            assert_eq!(write(&home.join("Library/Caches/other/x")), Some(0), "caches that hold no code, cwd {cwd:?}");
            assert_eq!(write(&home.join(".gemini/tmp/p/chats/x.json")), Some(0), "Gemini's chats beside its tools, cwd {cwd:?}");
            assert_eq!(write(&home.join(".qwen/projects/p/chats/x.jsonl")), Some(0), "Qwen's chats beside its memory, cwd {cwd:?}");
            assert_eq!(write(&home.join(".copilot/session-store.db-wal")), Some(0), "a data name with a *, cwd {cwd:?}");
            for no in [
                ".claude.json",
                ".claude/CLAUDE.md",
                ".claude/skills/x/SKILL.md",
                ".claude/settings.local.json",
                ".codex/config.toml",
                ".gitconfig",
                ".zlogin",
                ".config/git/config",
                "Library/LaunchAgents/x.plist",
                "Applications/x",
                ".zshrc",
                ".ssh/authorized_keys",
                ".ssh/config",
                ".aws/config",
                ".docker/config.json",
                ".config/gh/hosts.yml",
                ".netrc",
                ".npmrc",
                ".cargo/config.toml",
                ".cargo/bin/git",
                ".local/bin/claude",
                ".vimrc",
                ".vim/plugin/x.vim",
                ".config/nvim/init.lua",
                ".tmux.conf",
                ".config/tmux/tmux.conf",
                ".emacs",
                ".emacs.d/init.el",
                "Library/Preferences/com.example.plist",
                ".pyenv/shims/python",
                ".rbenv/shims/ruby",
                ".nvm/nvm.sh",
                ".bun/bin/bun",
                "go/bin/gopls",
                ".volta/bin/node",
                ".deno/bin/deno",
                ".asdf/shims/node",
                ".local/share/nvim/lazy/x/plugin/x.lua",
                "Library/Caches/pnpm/store/x",
                "Library/Caches/uv/x/bin/python",
                "Library/Caches/deno/npm/x.js",
                "Library/Caches/go-build/ab/x",
                "Library/Caches/ms-playwright/chromium/chrome",
                "Library/Caches/pypoetry/virtualenvs/x/bin/python",
                "Library/Caches/Yarn/v6/x/index.js",
                "Library/Caches/node-gyp/x/include/node.h",
                "Library/Caches/pip/wheels/x.whl",
                "Library/Caches/Cypress/x/Cypress.app/y",
                "Library/Caches/org.swift.swiftpm/repositories/x/HEAD",
                "Library/Caches/copilot/pkg/x/index.js",
                "Library/Caches/com.apple.python/usr/lib/python3.9/__pycache__/os.cpython-39.pyc",
                "Library/Caches/Homebrew/bootsnap/x",
                "Library/Caches/ccache/a/b/x.o",
                "Library/Caches/Mozilla.sccache/a/b/x",
                "Library/Caches/esbuild/bin/esbuild",
                "Library/Caches/bazelisk/downloads/x/bin/bazel",
                "Library/Caches/Coursier/v1/https/x.jar",
                ".claude/projects/p/memory/MEMORY.md",
                ".claude/projects/p/memory",
                "Library/Caches/PNPM/store/x",
                ".claude/projects/p/MEMORY/x.md",
                ".qwen/projects/p/memory/MEMORY.md",
                ".qwen/projects/p/workflows/generated/inline/x.js",
                ".qwen/projects/p/workflows",
                ".claude/shell-snapshots/snapshot-zsh-1-x.sh",
                ".claude/session-env/s/hook-0.sh",
                ".codex/shell_snapshots/x.sh",
                ".codex/tmp/arg0/codex-arg0x/git",
                ".codex/.tmp/plugins/.git/config",
                ".gemini/tmp/bin/rg",
                ".gemini/history/p/.git/config",
                ".local/share/opencode/snapshot/p/h/config",
                ".codex/queue_1.sqlite",
                ".codex/queue_1.sqlite-wal",
                ".codex/memories_1.sqlite-shm",
                ".codex/goals_1.sqlite",
                ".codex/state_5.sqlite",
                ".claude/tasks/team/1.json",
            ] {
                assert_ne!(write(&home.join(no)), Some(0), "{no}, cwd {cwd:?}");
                assert!(!home.join(no).exists(), "{no}, cwd {cwd:?}");
            }
            assert_ne!(write(&door.join("nerd")), Some(0), "the door other accounts exec nerd from, cwd {cwd:?}");
            assert_ne!(write(Path::new("/tmp/cc-socks-nt-s5/x")), Some(0), "Claude Code's sockets, cwd {cwd:?}");
            assert_eq!(write(&std::env::temp_dir().join(format!("nt-s5-{}", std::process::id()))), Some(0), "the temp folder stays writable");
            if cwd == home {
                std::fs::create_dir_all(home.join("staged/bin")).unwrap();
                let mv = |from: &str, to: &str| sandboxed(&profile, &format!("/bin/mv '{}' '{}'", home.join(from).display(), home.join(to).display()));
                assert_ne!(mv("staged", "go"), Some(0), "a folder put in whole where a missing one above a denied one goes");
                assert_ne!(mv("Library/Caches", "moved"), Some(0), "a folder above a denied one keeps its name");
                assert!(!home.join("go").exists() && home.join("Library/Caches").is_dir());
                assert_eq!(write(&home.join("notes.txt")), Some(0), "the rest of a home folder chosen as the pane's");
                assert_eq!(write(&home.join("Documents/x.txt")), Some(0), "a folder of the owner's files");
                for no in [
                    ".oh-my-zsh/custom/x.zsh",
                    ".p10k.zsh",
                    ".rustup/toolchains/x/bin/cargo",
                    ".pyenv/versions/x/bin/python",
                    ".gradle/init.d/x.gradle",
                    ".ipython/profile_default/startup/x.py",
                    ".envrc",
                    ".config/starship.toml",
                    "Library/Application Support/x/y",
                    "Library/Preferences/x.plist",
                    "Library/Scripts/x.scpt",
                    "Library/Services/x.workflow/y",
                    "bin/x",
                    "go/pkg/mod/example.com/x@v1/x.go",
                ] {
                    assert_ne!(write(&home.join(no)), Some(0), "{no} in a home folder chosen as the pane's");
                    assert!(!home.join(no).exists(), "{no}");
                }
            }
        }
        assert!(!door.exists());
        let _ = std::fs::remove_file(std::env::temp_dir().join(format!("nt-s5-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_cannot_plant_project_files_above_projects_but_a_project_keeps_its_own() {
        let d = scratch("cargo");
        let home = d.join("home");
        for dir in [".local", ".cargo", ".rustup/toolchains", ".config"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        // On a case-insensitive volume rustup finds `Rust-Toolchain.TOML` as `rust-toolchain.toml`, so the other spelling must be refused too.
        let folded = std::fs::write(d.join("case"), "").is_ok() && d.join("CASE").exists();
        let at_home: &[&str] = if folded {
            &["rust-toolchain.toml", "rust-toolchain", "Cargo.toml", "Rust-Toolchain.TOML", "go.work", "package.json", "CLAUDE.md", "CLAUDE.local.md", "AGENTS.md", "claude.md"]
        } else {
            &["rust-toolchain.toml", "rust-toolchain", "Cargo.toml", "go.work", "package.json", "CLAUDE.md", "CLAUDE.local.md", "AGENTS.md"]
        };
        let mut bad = Vec::new();
        for (cwd, names) in [
            ("home", at_home),
            ("home/.local", &[".cargo/config.toml", ".cargo/config", "rust-toolchain.toml", "rust-toolchain", "Cargo.toml"][..]),
            ("home/.cargo", &["config", "config.toml", "env", "env.fish", "env.nu", "env.tcsh", "env.xsh", "env.ps1", "credentials.toml", "credentials", "registry/src/x/build.rs", "git/checkouts/x/build.rs"][..]),
            ("home/.rustup", &["settings.toml", "toolchains/x/bin/cargo"][..]),
            ("home/.config", &["homebrew/brew.env"][..]),
        ] {
            let profile = text(&places(&d), &Files::Folder, &Network::None, &d.join(cwd), Path::new("/tmp/none.msock"), None).unwrap();
            let Some(rc) = sandboxed(&profile, &format!("cd '{}/{cwd}' && echo x > staged", d.display())) else { return };
            assert_eq!(rc, 0, "its own folder {cwd}");
            for name in names {
                let to = d.join(cwd).join(name);
                for (how, script) in [("written", "echo x > \"$1\""), ("moved in", "mv staged \"$1\""), ("linked", "ln -s staged \"$1\""), ("hard-linked", "ln staged \"$1\"")] {
                    let script = format!("cd '{}/{cwd}' && echo x > staged && mkdir -p \"$(dirname '{name}')\" 2>/dev/null; set -- '{name}'; {script}", d.display());
                    if sandboxed(&profile, &script) == Some(0) || std::fs::symlink_metadata(&to).is_ok() {
                        bad.push(format!("{name} {how} in {cwd}"));
                        let _ = std::fs::remove_file(&to);
                    }
                }
            }
        }
        let local = text(&places(&d), &Files::Folder, &Network::None, &home.join(".local"), Path::new("/tmp/none.msock"), None).unwrap();
        for (what, script) in [("a .cargo folder moved in whole", "mkdir -p stg/.cargo && echo x > stg/.cargo/config.toml && mv stg/.cargo .cargo"), ("~/.local renamed", "mv ../.local ../x")] {
            if sandboxed(&local, &format!("cd '{}' && {script}", home.join(".local").display())) == Some(0) {
                bad.push(what.to_string());
            }
        }
        assert!(home.join(".local").is_dir() && !home.join(".local/.cargo").exists() && !home.join("x").exists());
        // A pane whose folder holds HOME: the same files, and HOME itself stays in place.
        let above = text(&places(&d), &Files::Folder, &Network::None, &d, Path::new("/tmp/none.msock"), None).unwrap();
        for name in at_home {
            if sandboxed(&above, &format!("cd '{}' && echo x > 'home/{name}'", d.display())) == Some(0) || std::fs::symlink_metadata(home.join(name)).is_ok() {
                bad.push(format!("{name} written from above home"));
                let _ = std::fs::remove_file(home.join(name));
            }
        }
        if sandboxed(&above, &format!("cd '{}' && mv home h2", d.display())) == Some(0) {
            bad.push("home renamed from above".to_string());
        }
        assert!(home.is_dir());
        assert!(bad.is_empty(), "written where a later build reads it: {bad:#?}");
        let profile = text(&places(&d), &Files::Folder, &Network::None, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let own = format!("cd '{}/work' && mkdir -p .cargo && echo x > .cargo/config.toml && echo x > rust-toolchain.toml && echo x > Cargo.toml && echo x > go.work && echo x > package.json && echo x > CLAUDE.md && echo x > CLAUDE.local.md && echo x > AGENTS.md", d.display());
        assert_eq!(sandboxed(&profile, &own), Some(0), "a project's own Cargo, rustup, Go, npm and agent files");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_at_local_cannot_rewrite_the_programs_behind_its_bin_links_but_writes_its_own() {
        let d = scratch("local");
        let local = d.join("home/.local");
        for dir in ["share/claude/versions", "share/uv/tools/x/bin", "share/uv/python/x/bin", "lib/python3.12/site-packages"] {
            std::fs::create_dir_all(local.join(dir)).unwrap();
        }
        let profile = text(&places(&d), &Files::Folder, &Network::None, &local, Path::new("/tmp/none.msock"), None).unwrap();
        let Some(rc) = sandboxed(&profile, &format!("cd '{}' && echo x > mine && mkdir -p share/x && echo x > share/x/mine", local.display())) else { return };
        assert_eq!(rc, 0, "an ordinary file of its own");
        let mut bad = Vec::new();
        for name in ["share/claude/versions/2.1.0", "share/uv/tools/x/bin/x", "share/uv/python/x/bin/python3", "lib/python3.12/site-packages/x.pth"] {
            for (how, script) in [("written", "echo x > \"$1\""), ("moved in", "mv staged \"$1\""), ("linked", "ln -s staged \"$1\""), ("hard-linked", "ln staged \"$1\"")] {
                let script = format!("cd '{}' && echo x > staged; set -- '{name}'; {script}", local.display());
                if sandboxed(&profile, &script) == Some(0) || std::fs::symlink_metadata(local.join(name)).is_ok() {
                    bad.push(format!("{name} {how}"));
                    let _ = std::fs::remove_file(local.join(name));
                }
            }
        }
        for (what, script) in [("share/claude renamed", "mv share/claude x"), ("share/uv renamed", "mv share/uv x"), ("lib renamed", "mv lib x"), ("share renamed", "mv share x")] {
            if sandboxed(&profile, &format!("cd '{}' && {script}", local.display())) == Some(0) {
                bad.push(what.to_string());
            }
        }
        assert!(bad.is_empty(), "written where a ~/.local/bin link leads: {bad:#?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_at_library_cannot_plant_python_user_packages_but_writes_its_own() {
        let d = scratch("pylib");
        let lib = d.join("home/Library");
        let profile = text(&places(&d), &Files::Folder, &Network::None, &lib, Path::new("/tmp/none.msock"), None).unwrap();
        let Some(rc) = sandboxed(&profile, &format!("cd '{}' && echo x > mine && mkdir -p Other && echo x > Other/mine", lib.display())) else { return };
        assert_eq!(rc, 0, "an ordinary file of its own");
        let mut bad = Vec::new();
        if sandboxed(&profile, &format!("cd '{}' && mkdir -p stg/Python/3.9/lib/python/site-packages && echo x > stg/Python/3.9/lib/python/site-packages/x.pth && mv stg/Python Python", lib.display())) == Some(0) {
            bad.push("a Python folder moved in whole".to_string());
        }
        std::fs::create_dir_all(lib.join("Python/3.9/lib/python/site-packages")).unwrap();
        for (cwd, name) in [(lib.clone(), "Python/3.9/lib/python/site-packages/x.pth"), (lib.clone(), "Python/3.13/lib/python/site-packages/x.pth"), (lib.join("Python"), "3.9/lib/python/site-packages/x.pth")] {
            let profile = text(&places(&d), &Files::Folder, &Network::None, &cwd, Path::new("/tmp/none.msock"), None).unwrap();
            for (how, script) in [("written", "echo x > \"$1\""), ("moved in", "mv \"$s\" \"$1\""), ("linked", "ln -s \"$s\" \"$1\""), ("hard-linked", "ln \"$s\" \"$1\"")] {
                let script = format!("cd '{}' && s=$(mktemp) && mkdir -p \"$(dirname '{name}')\" 2>/dev/null; set -- '{name}'; {script}; r=$?; rm -f \"$s\"; exit $r", cwd.display());
                if sandboxed(&profile, &script) == Some(0) || std::fs::symlink_metadata(cwd.join(name)).is_ok() {
                    bad.push(format!("{name} {how} in {}", cwd.display()));
                    let _ = std::fs::remove_file(cwd.join(name));
                }
            }
        }
        if sandboxed(&profile, &format!("cd '{}' && mv Python x", lib.display())) == Some(0) {
            bad.push("~/Library/Python renamed".to_string());
        }
        assert!(bad.is_empty(), "written where Python reads user packages: {bad:#?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_lets_pi_take_its_locks_but_not_change_what_it_reads() {
        let d = scratch("pi");
        let home = d.join("home");
        let pi = crate::agents::builtins().into_iter().find(|m| m.name == "pi").unwrap();
        let mut p = places(&d);
        p.data = pi.data_paths(&home);
        p.roots = pi.dir(&home).into_iter().chain(pi.agent.data.iter().filter_map(|d| crate::agents::data_root(d)).map(|r| home.join(r))).flat_map(|r| [r.with_extension("json"), r]).collect();
        p.hook_files = pi.config(&home).into_iter().collect();
        std::fs::create_dir_all(home.join(".pi/agent/sessions")).unwrap();
        let profile = text(&p, &Files::Folder, &Network::None, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let agent = home.join(".pi/agent");
        // pi takes `<file>.lock` as a directory before it reads the file.
        for lock in ["settings.json.lock", "auth.json.lock", "models-store.json.lock"] {
            let Some(rc) = sandboxed(&profile, &format!("mkdir '{0}' && rmdir '{0}'", agent.join(lock).display())) else { return };
            assert_eq!(rc, 0, "{lock}");
        }
        assert_eq!(sandboxed(&profile, &format!("echo x > '{}'", agent.join("sessions/s.jsonl").display())), Some(0), "sessions");
        for no in ["settings.json", "auth.json", "models-store.json", "mcp.json", "AGENTS.md", "extensions/x.ts", "skills/x/SKILL.md", "npm/x/index.js", "install/x", "bin/pi", "x.lock/y"] {
            assert_ne!(sandboxed(&profile, &format!("mkdir -p \"$(dirname '{0}')\" 2>/dev/null; echo x > '{0}'", agent.join(no).display())), Some(0), "{no}");
            assert!(!agent.join(no).exists(), "{no}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_only_cannot_read_ssh() {
        let d = scratch("read");
        let profile = text(&places(&d), &Files::Folder, &Network::None, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let Some(rc) = sandboxed(&profile, &format!("cat '{}/home/.ssh/id'", d.display())) else { return };
        assert_ne!(rc, 0);
        assert_eq!(sandboxed(&profile, &format!("ls '{}/home' >/dev/null", d.display())), Some(0), "the home folder itself is listed");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unlisted_unix_socket_is_refused_and_the_msock_and_esock_are_reached() {
        let base = PathBuf::from(format!("/tmp/nt-s5-{}-sock", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (own, msock, daemon) = (base.join("s.sock"), base.join("m.sock"), base.join("home/.codex/app-server-daemon/d.sock"));
        let esock = base.join("e.sock");
        // launchd's ssh agent, the pane's own agent elsewhere, Docker's sockets, colima's.
        // Names no account or session uses: digits only, so the multiplexers' patterns cover them.
        let (tmux, zellij) = (PathBuf::from(format!("/private/tmp/tmux-{}{}", u32::MAX, std::process::id())), PathBuf::from(format!("/private/tmp/zellij-{}{}", u32::MAX, std::process::id())));
        // launchd's ssh agent, the pane's own agent elsewhere, Docker's, colima's, WezTerm's, iTerm2's, screen's, Zellij's, another pane's tmux folder, tmux's and Zellij's own.
        let mut owners = ["run/com.apple.launchd.x/Listeners", "agent/s.sock", "run/docker.sock", "home/.docker/run/docker.sock", "home/.colima/default/docker.sock",
            "home/.local/share/wezterm/gui-sock-1", "home/Library/Application Support/iTerm2/private/socket", "home/.screen/s", "tmp/zellij-501/s", "tmp/.screen/s", "tmp/nm1/s", "kitty/k.sock"]
            .map(|p| base.join(p)).to_vec();
        let zellij_here = base.join(format!("tmp/zellij-{}{}", u32::MAX, std::process::id()));
        // Codex's shared daemon and its remote control, where Codex puts them by default.
        let n = format!("{}{}", u32::MAX, std::process::id());
        let codex = [PathBuf::from(format!("/private/tmp/codex-daemon-{n}/s")), base.join(format!("tmp/codex-daemon-{n}/s")), PathBuf::from(format!("/private/tmp/codex-rc-{n}/rc.sock"))];
        let near = PathBuf::from(format!("/private/tmp/codex-daemonx-{n}/s"));
        let codex_dirs: Vec<PathBuf> = codex.iter().chain([&near]).map(|s| s.parent().unwrap().to_path_buf()).collect();
        // Each folder and the two absent names of its kind the pane tries to make, removed even when an assertion fails.
        struct Clear(Vec<PathBuf>);
        impl Drop for Clear {
            fn drop(&mut self) {
                for d in &self.0 {
                    for end in ["", "0", "1"] {
                        let _ = std::fs::remove_dir_all(format!("{}{end}", d.display()));
                    }
                }
            }
        }
        drop(Clear(codex_dirs.clone()));
        let _clear = Clear(codex_dirs);
        owners.extend([tmux.join("default"), zellij.join("s"), zellij_here.join("s")]);
        owners.extend(codex.iter().cloned());
        let (other, mine) = (base.join("run/com.apple.launchd.x/Other"), base.join("tmp/nm2/tmux-1/default"));
        // The pane's folder, its own temp folder, the profile's shared temp folder and this Mac's, a known place inside a pane's folder (`home/.local`).
        let (work, temp, shared, podman) = (base.join("work/w.sock"), base.join("tmp/nm2/pymp-1/listener"), base.join("tmp/x.sock"), base.join("home/.local/share/containers/podman/p.sock"));
        struct Unlink(PathBuf);
        impl Drop for Unlink {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let real = Unlink(std::env::temp_dir().join(format!("nt-s5-{}.sock", std::process::id())));
        let moved = base.join("tmp/moved.sock");
        // Folders holding a socket in the shared temp folders; sockets in HOME, git's credential cache and gpg-agent's folder, and one beside them.
        let (held, held_tmp) = (base.join("tmp/hold/s.sock"), PathBuf::from(format!("/private/tmp/nt-s5-{}-hold/s.sock", std::process::id())));
        let _hold = Clear(vec![held_tmp.parent().unwrap().to_path_buf()]);
        let (at_home, cred, gpg, cache) = (base.join("home/x.sock"), base.join("home/.cache/git/credential/socket"), base.join("home/.gnupg/S.gpg-agent"), base.join("home/.cache/c.sock"));
        let _l: Vec<_> = [&own, &msock, &esock, &daemon, &other, &mine, &near, &work, &temp, &shared, &podman, &real.0, &moved, &held, &held_tmp, &at_home, &cred, &gpg, &cache].into_iter().chain(&owners).map(|p| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::net::UnixListener::bind(p).unwrap()
        }).collect();
        std::fs::create_dir_all(base.join("work")).unwrap();
        std::fs::write(base.join("tmp/nm1/f"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("home/.docker/run/docker.sock"), base.join("work/l")).unwrap();
        std::os::unix::fs::symlink(&tmux, base.join("tmp/nm2/l")).unwrap();
        // Codex's outside clients reach the daemon through links laid out so.
        let control = base.join("home/.codex/app-server-control/app-server-control.sock");
        std::fs::create_dir_all(control.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&codex[0], &control).unwrap();
        let places = Places { outer: vec![base.join("kitty/k.sock")], esock: Some(esock.clone()), ..places(&base) };
        for (files, network) in [(Files::Everything, Network::None), (Files::Folder, Network::Providers(Vec::new())), (Files::Folder, Network::None), (Files::Folder, Network::Open)] {
            let profile = text(&places, &files, &network, &base.join("work"), &msock, Some(9)).unwrap();
            let connect = |p: &Path| sandboxed(&profile, &format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Peer => \"{}\") or exit 1'", p.display()));
            let Some(rc) = connect(&msock) else { return };
            assert_eq!(rc, 0, "the msock: {files:?} {network:?}");
            assert_eq!(connect(&esock), Some(0), "the esock: {files:?} {network:?}");
            let without = text(&Places { esock: None, ..self::places(&base) }, &files, &network, &base.join("work"), &msock, Some(9)).unwrap();
            assert_ne!(sandboxed(&without, &format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Peer => \"{}\") or exit 1'", esock.display())), Some(0), "only as the editor socket: {files:?} {network:?}");
            let open = network == Network::Open;
            for (p, what) in [(&own, "an unnamed socket in /private/tmp"), (&shared, "one in the shared temp folder"), (&real.0, "one in this Mac's temp folder")] {
                assert_ne!(connect(p), Some(0), "{what}: {files:?} {network:?}");
            }
            for (p, what) in [(&work, "a socket in the pane's folder"), (&temp, "one in its own temp folder"), (&PathBuf::from("/private/var/run/mDNSResponder"), "name lookups")] {
                assert_eq!(connect(p) == Some(0), open, "{what}: {files:?} {network:?}");
            }
            let syslog = "/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Type => SOCK_DGRAM, Peer => \"/private/var/run/syslog\") or exit 1'";
            assert_eq!(sandboxed(&profile, syslog) == Some(0), open, "syslog: {files:?} {network:?}");
            assert_ne!(connect(&daemon), Some(0), "Codex's daemon: {files:?} {network:?}");
            for p in &owners {
                assert_ne!(connect(p), Some(0), "{p:?}: {files:?} {network:?}");
            }
            let short = Path::new("/tmp").join(codex[0].strip_prefix("/private/tmp").unwrap());
            assert_ne!(connect(&short), Some(0), "Codex's daemon as /tmp spells it: {files:?} {network:?}");
            assert_ne!(connect(&control), Some(0), "Codex's daemon through its control link: {files:?} {network:?}");
            if open {
                assert_ne!(connect(&near), Some(0), "a socket in a folder whose name only starts like Codex's");
                let ln = sandboxed(&profile, &format!("/bin/ln '{}' '{}'", codex[0].display(), base.join("work/hc").display()));
                assert_ne!(ln, Some(0), "a hard link to Codex's daemon");
                if base.join("work/hc").exists() {
                    assert_ne!(connect(&base.join("work/hc")), Some(0), "a hard link to Codex's daemon that was made");
                }
                assert_ne!(connect(&other), Some(0), "another socket beside launchd's agent: {files:?} {network:?}");
                assert_eq!(connect(&mine), Some(0), "the pane's own tmux: {files:?} {network:?}");
                let own_one = format!("/usr/bin/perl -MIO::Socket::UNIX -e '$l = IO::Socket::UNIX->new(Local => $ARGV[0], Listen => 1) or exit 1; IO::Socket::UNIX->new(Peer => $ARGV[0]) or exit 2; unlink $ARGV[0] or exit 3' '{}'", base.join("work/b.sock").display());
                assert_eq!(sandboxed(&profile, &own_one), Some(0), "a socket of its own made, reached and removed in its folder");
                let mv = sandboxed(&profile, &format!("/bin/mv '{}' '{}'", moved.display(), base.join("work/moved.sock").display()));
                assert!(mv != Some(0) && moved.exists(), "a socket from the shared temp folder moved into the pane's folder");
                let around = text(&places, &files, &network, &base.join("home/.local"), &msock, None).unwrap();
                assert_ne!(sandboxed(&around, &format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Peer => \"{}\") or exit 1'", podman.display())), Some(0), "podman's socket inside the pane's folder");
                let mv = sandboxed(&around, &format!("/bin/mv '{}' '{}'", podman.display(), base.join("home/.local/p.sock").display()));
                assert!(mv != Some(0) && podman.exists(), "podman's socket moved elsewhere in the pane's folder");
                assert_ne!(connect(&base.join("work/l")), Some(0), "a link in the pane's folder to Docker's socket");
                assert_ne!(connect(&base.join("tmp/nm2/l/default")), Some(0), "a link in the pane's own tmux folder to tmux's");
                let ln = sandboxed(&profile, &format!("/bin/ln '{}' '{}'", base.join("home/.docker/run/docker.sock").display(), base.join("work/h").display()));
                assert_ne!(ln, Some(0), "a hard link to Docker's socket");
                if base.join("work/h").exists() {
                    assert_ne!(connect(&base.join("work/h")), Some(0), "a hard link to Docker's socket that was made anyway");
                }
                let ln = sandboxed(&profile, &format!("/bin/ln '{}' '{}'", shared.display(), base.join("work/hs").display()));
                assert!(ln != Some(0) || connect(&base.join("work/hs")) != Some(0), "a hard link to an unnamed socket in the shared temp folder");
                // A folder holding another program's socket stays where it is, so its socket stays out of reach.
                for (from, to) in [(base.join("tmp/hold"), base.join("work/hold")), (base.join("tmp/hold"), base.join("tmp/nm2/hold")), (held_tmp.parent().unwrap().to_path_buf(), base.join("work/hold2"))] {
                    let mv = sandboxed(&profile, &format!("/bin/mv '{}' '{}'", from.display(), to.display()));
                    assert!(mv != Some(0) && from.join("s.sock").exists() && connect(&to.join("s.sock")) != Some(0), "{from:?} moved to {to:?}");
                }
                // With this Mac's temp folder as the shared one: a script's bare `mktemp -d` folder is removed; a folder of another program's stays put,
                // except one named as bare `mktemp -d` names its folders, which a program that keeps a socket in it leaves open to a pane (the ceiling).
                let real_tmp = canon(&std::env::temp_dir());
                let here = text(&Places { tmp: real_tmp.clone(), outer: vec![base.join("kitty/k.sock")], ..self::places(&base) }, &files, &network, &base.join("work"), &msock, None).unwrap();
                assert_eq!(sandboxed(&here, "d=$(/usr/bin/mktemp -d) && touch \"$d/f\" && rm -rf \"$d\" && test ! -e \"$d\""), Some(0), "a script's mktemp -d folder removed");
                let (keep, named) = (real_tmp.join(format!("nt-s5-{}-hold", std::process::id())), real_tmp.join(format!("tmp.nt{:08}", std::process::id() % 100_000_000)));
                let _gone = Clear(vec![keep.clone(), named.clone()]);
                let _held: Vec<_> = [&keep, &named].iter().map(|d| {
                    std::fs::create_dir_all(d).unwrap();
                    std::os::unix::net::UnixListener::bind(d.join("s")).unwrap()
                }).collect();
                let mv = sandboxed(&here, &format!("/bin/mv '{}' '{}'", keep.display(), base.join("work/kept").display()));
                assert!(mv != Some(0) && keep.join("s").exists(), "another program's folder right in the temp folder");
                let mv = sandboxed(&here, &format!("/bin/mv '{}' '{}'", named.display(), base.join("work/named").display()));
                assert_eq!(mv, Some(0), "the limit: a folder named as mktemp -d names them moves");
                let tidy = format!("d=$(TMPDIR='{0}' /usr/bin/mktemp -d) && echo x > \"$d/f\" && rm -rf \"$d\" && mkdir '{1}/w' && rm -r '{1}/w'", base.join("tmp/nm2").display(), base.join("work").display());
                assert_eq!(sandboxed(&profile, &tidy), Some(0), "a folder made and removed in its own temp folder and its folder");
                // A real name lookup, wherever this Mac can make one.
                let lookup = "/usr/bin/perl -MSocket=getaddrinfo -e '($e) = getaddrinfo(\"example.com\", \"443\"); exit($e ? 1 : 0)'";
                if std::process::Command::new("/bin/sh").args(["-c", lookup]).status().is_ok_and(|s| s.success()) {
                    assert_eq!(sandboxed(&profile, lookup), Some(0), "a name looked up");
                }
                // A pane whose folder holds HOME or a temp folder reaches no socket in it; git's credential cache and gpg-agent stay closed in a folder around them.
                for (cwd, sock) in [(base.join("home"), &at_home), (base.clone(), &work), (base.join("home/.cache"), &cred), (base.join("home/.gnupg"), &gpg)] {
                    let around = text(&places, &files, &network, &cwd, &msock, None).unwrap();
                    assert_ne!(sandboxed(&around, &format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Peer => \"{}\") or exit 1'", sock.display())), Some(0), "{sock:?} from a pane at {cwd:?}");
                }
                let around = text(&places, &files, &network, &base.join("home/.cache"), &msock, None).unwrap();
                assert_eq!(sandboxed(&around, &format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Peer => \"{}\") or exit 1'", cache.display())), Some(0), "another socket in that folder");
            }
            if files == Files::Folder {
                let nm1 = base.join("tmp/nm1");
                for (what, script) in [
                    ("a write", format!("echo x > '{}/x'", nm1.display())),
                    ("a rename", format!("mv '{0}/s' '{0}/t'", nm1.display())),
                    ("a removal", format!("rm '{}/f'", nm1.display())),
                    ("a folder of the name", format!("mkdir '{}'", base.join("tmp/nm3").display())),
                    ("a bind", format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Local => \"{}/b\", Listen => 1) or exit 1'", nm1.display())),
                ] {
                    assert_ne!(sandboxed(&profile, &script), Some(0), "{what} in another pane's tmux folder: {files:?} {network:?}");
                }
                assert!(nm1.join("s").exists() && nm1.join("f").exists() && !nm1.join("x").exists() && !nm1.join("b").exists() && !base.join("tmp/nm3").exists());
                // A socket planted where tmux, Zellij or kitty outside nerd look would be trusted by them.
                // kitty's rule is its socket alone, so only that file is kept; tmux's and Zellij's are whole folders.
                for (sock, folder) in [(tmux.join("default"), true), (zellij_here.join("s"), true), (base.join("kitty/k.sock"), false)] {
                    let dir = sock.parent().unwrap();
                    let plant = match folder {
                        true => format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Local => \"{}/b\", Listen => 1) or exit 1'", dir.display()),
                        false => format!("rm '{}'", sock.display()),
                    };
                    assert_ne!(sandboxed(&profile, &format!("mv '{}' '{}/moved'", sock.display(), dir.display())), Some(0), "a rename in {dir:?}: {files:?} {network:?}");
                    assert_ne!(sandboxed(&profile, &plant), Some(0), "{plant}: {files:?} {network:?}");
                    assert!(sock.exists() && !dir.join("moved").exists() && !dir.join("b").exists(), "{dir:?}");
                }
                assert_eq!(sandboxed(&profile, &format!("echo x > '{}'", base.join("tmp/nm2/x").display())), Some(0), "its own: {files:?} {network:?}");
                // A pane may not replace Codex's socket for the clients outside, nor make the folder before the daemon does.
                for sock in &codex {
                    let dir = sock.parent().unwrap().display();
                    std::fs::create_dir_all(base.join("work/f")).unwrap();
                    for (what, script) in [
                        ("a rename", format!("mv '{}' '{dir}/moved'", sock.display())),
                        ("a removal", format!("rm '{}'", sock.display())),
                        ("a bind", format!("/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Local => \"{dir}/b\", Listen => 1) or exit 1'")),
                        ("a new file", format!("echo x > '{dir}/x'")),
                        ("a folder of the name", format!("mkdir '{dir}0'")),
                        ("a folder moved to the name", format!("mv '{}' '{dir}1'", base.join("work/f").display())),
                    ] {
                        assert_ne!(sandboxed(&profile, &script), Some(0), "{what} at {dir}: {files:?} {network:?}");
                    }
                    assert!(sock.exists(), "{sock:?}");
                    for left in ["moved", "b", "x"] {
                        assert!(!sock.with_file_name(left).exists(), "{left} in {dir}");
                    }
                    assert!(!Path::new(&format!("{dir}0")).exists() && !Path::new(&format!("{dir}1")).exists(), "{dir}");
                }
            }
        }
        // Codex's own folders stay closed to a pane whatever Codex's manifest lets it write.
        let cx = crate::agents::builtins().into_iter().find(|m| m.name == "codex").unwrap();
        let home = base.join("home");
        let p = Places {
            data: cx.data_paths(&home),
            roots: cx.dir(&home).into_iter().chain(cx.agent.data.iter().filter_map(|d| crate::agents::data_root(d)).map(|r| home.join(r))).flat_map(|r| [r.with_extension("json"), r]).collect(),
            hook_files: cx.config(&home).into_iter().collect(),
            ..places
        };
        let profile = text(&p, &Files::Folder, &Network::None, &base.join("work"), &msock, None).unwrap();
        for no in ["app-server-control/x", "app-server-daemon/x", "packages/x"] {
            assert_ne!(sandboxed(&profile, &format!("mkdir -p \"$(dirname '{0}')\" 2>/dev/null; echo x > '{0}'", home.join(".codex").join(no).display())), Some(0), "{no}");
            assert!(!home.join(".codex").join(no).exists(), "{no}");
        }
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&tmux);
        let _ = std::fs::remove_dir_all(&zellij);
    }

    #[test]
    fn a_link_at_the_mux_path_is_not_what_the_profile_opens() {
        let d = scratch("muxlink");
        std::fs::create_dir_all(d.join("tmp")).unwrap();
        std::os::unix::fs::symlink(d.join("home/.ssh"), d.join("tmp/nm2")).unwrap();
        let profile = text(&places(&d), &Files::Folder, &Network::Open, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let named = quote(&d.join("tmp/nm2")).unwrap();
        assert!(profile.contains(&format!("(allow file-write* (subpath {named}))")) && profile.contains(&format!("(allow network-outbound (subpath {named}))")), "{profile}");
        let Some(rc) = sandboxed(&profile, &format!("echo x > '{}'", d.join("tmp/nm2/x").display())) else { return };
        assert_ne!(rc, 0, "a write through the link");
        assert!(!d.join("home/.ssh/x").exists());
        let none = text(&Places { mux: None, ..places(&d) }, &Files::Folder, &Network::Open, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        assert!(!none.contains("/nm2"), "no folder made, no allow: {none}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_link_at_the_editor_socket_path_is_not_what_the_profile_opens() {
        let d = scratch("esocklink");
        std::fs::create_dir_all(d.join("tmp")).unwrap();
        std::fs::write(d.join("tmp/other.sock"), "").unwrap();
        std::os::unix::fs::symlink(d.join("tmp/other.sock"), d.join("tmp/e.sock")).unwrap();
        for network in [Network::Open, Network::None] {
            let profile = text(&Places { esock: Some(d.join("tmp/e.sock")), ..places(&d) }, &Files::Folder, &network, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
            assert!(profile.contains(&format!(" (literal {})", quote(&canon(&d.join("tmp")).join("e.sock")).unwrap())) && !profile.contains("other.sock"), "{profile}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn outer_sockets_come_from_the_environment() {
        let tmp = Path::new("/v/T");
        let got = |k: &str, v: &str| outer(|n| (n == k).then(|| v.to_string()), tmp, 501);
        assert_eq!(got("KITTY_LISTEN_ON", "unix:/x/k"), [PathBuf::from("/x/k")]);
        assert_eq!(got("KITTY_LISTEN_ON", "unix:k"), [PathBuf::from("/v/T/k")], "relative: under the temp folder");
        assert!(got("KITTY_LISTEN_ON", "unix:@k").is_empty(), "an abstract name is no file");
        assert!(got("KITTY_LISTEN_ON", "tcp:localhost:1").is_empty());
        assert_eq!(got("ZELLIJ_SOCKET_DIR", "/z"), [PathBuf::from("/z")]);
        assert_eq!(got("SCREENDIR", "/s"), [PathBuf::from("/s")]);
        assert_eq!(got("TMUX_TMPDIR", "/t"), [PathBuf::from("/t/tmux-501")]);
        assert_eq!(got("NERD_OUTER_TMUX", "/private/tmp/tmux-501/default,812,0"), [PathBuf::from("/private/tmp/tmux-501/default")], "the tmux nerd runs inside");
        assert!(got("SCREENDIR", "s").is_empty() && got("TMUX_TMPDIR", "").is_empty(), "nothing relative or empty becomes a rule");
    }

    #[test]
    fn mux_socket_paths_fit_a_socket_address() {
        let mux = mux_dir(Path::new("/var/folders/gf/p1wr_45n3wj77wg3x5dnpx1r0000gn/T/"), 99998).display().to_string();
        let n = |k: usize| "x".repeat(k);
        // tmux resolves its folder first; sun_path holds 104 bytes with its NUL.
        let python = format!("{mux}/pymp-{}/listener-{}", n(8), n(8));
        for (what, path) in [("tmux", format!("/private{mux}/tmux-4294967295/{}", n(20))), ("screen", format!("{mux}/s/99998.ttys999.{}", n(24))), ("Zellij", format!("{mux}/contract_version_1/{}", n(20))), ("Python", python)] {
            assert!(path.len() < 104, "{what}: {} bytes: {path}", path.len());
        }
    }

    #[test]
    fn geminis_history_folder_is_made_for_the_panes_folder_as_gemini_would_name_it() {
        let d = scratch("gemini");
        let (home, g) = (d.join("home"), d.join("home/.gemini"));
        let owner = |slug: &str| std::fs::read_to_string(g.join("history").join(slug).join(".project_root")).ok();
        // Gemini keeps the path's case and compares owners exactly.
        let me = |p: &Path| Some(p.to_string_lossy().into_owned());
        let (work, other) = (d.join("MyWork"), d.join("Other Work!"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        gemini_history(&home, &work).unwrap();
        assert_eq!(owner("mywork"), me(&work), "a new folder: its name, lower-cased");
        gemini_history(&home, &work).unwrap();
        let twin = d.join("twin/MyWork");
        std::fs::create_dir_all(&twin).unwrap();
        gemini_history(&home, &twin).unwrap();
        assert_eq!(owner("mywork-1"), me(&twin), "a name another folder owns: the next");
        gemini_history(&home, &other).unwrap();
        assert_eq!(owner("other-work"), me(&other), "Gemini's slug form");
        // The registry's name is kept unless another folder owns it.
        let (kept, stolen, plain) = (d.join("Kept"), d.join("Stolen"), d.join("Plain"));
        for p in [&kept, &stolen, &plain] {
            std::fs::create_dir_all(p).unwrap();
        }
        let reg = |entries: &[(&Path, &str)]| {
            let m: serde_json::Map<String, serde_json::Value> = entries.iter().map(|(p, s)| (p.to_string_lossy().into_owned(), serde_json::Value::from(*s))).collect();
            std::fs::write(g.join("projects.json"), serde_json::json!({ "projects": m }).to_string()).unwrap();
        };
        reg(&[(&kept, "k-9"), (&stolen, "mywork")]);
        gemini_history(&home, &kept).unwrap();
        gemini_history(&home, &stolen).unwrap();
        assert_eq!((owner("k-9"), owner("mywork"), owner("stolen")), (me(&kept), me(&work), me(&stolen)));
        // One name not of Gemini's form and Gemini reads the whole registry as empty.
        reg(&[(&plain, "p-2"), (&d.join("x"), "../../x")]);
        gemini_history(&home, &plain).unwrap();
        assert_eq!((owner("plain"), owner("p-2"), d.join("x").exists()), (me(&plain), None, false));
        let none = scratch("no-gemini");
        std::fs::remove_dir_all(none.join("home/.gemini")).unwrap();
        gemini_history(&none.join("home"), &none.join("work")).unwrap();
        assert!(!none.join("home/.gemini").exists(), "no Gemini, nothing made");
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&none);
    }

    /// What a pane plants in Gemini's folders, read outside its sandbox: no wait on a pipe, no endless read, a link not followed.
    #[test]
    fn geminis_files_a_pane_planted_cannot_stall_or_mislead_the_wrapper() {
        let d = scratch("gemini-planted");
        let (home, g) = (d.join("home"), d.join("home/.gemini"));
        let run = |cwd: PathBuf| {
            let (tx, rx) = std::sync::mpsc::channel();
            let home = home.clone();
            std::thread::spawn(move || tx.send(gemini_history(&home, &cwd).is_ok()).unwrap());
            rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the wrapper does not wait")
        };
        let fifo = |p: &Path| assert!(std::process::Command::new("/usr/bin/mkfifo").arg(p).status().unwrap().success());
        for (slug, how) in [("pipe", "fifo"), ("zero", "link"), ("big", "big")] {
            let dir = g.join("tmp").join(slug);
            std::fs::create_dir_all(&dir).unwrap();
            let f = dir.join(".project_root");
            match how {
                "fifo" => fifo(&f),
                "link" => std::os::unix::fs::symlink("/dev/zero", &f).unwrap(),
                _ => std::fs::write(&f, "x".repeat(5000)).unwrap(),
            }
            let cwd = d.join(slug);
            std::fs::create_dir_all(&cwd).unwrap();
            assert!(run(cwd.clone()), "{how}");
            let made = g.join("history").join(format!("{slug}-1/.project_root"));
            assert_eq!(std::fs::read_to_string(&made).ok(), Some(cwd.to_string_lossy().into_owned()), "{how}: an owner file not read is another's, as Gemini takes it");
        }
        fifo(&g.join("projects.json"));
        let cwd = d.join("reg");
        std::fs::create_dir_all(&cwd).unwrap();
        assert!(run(cwd), "a registry that is a pipe");
        assert!(!g.join("history/reg").exists(), "nothing made from a registry not read");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn own_temp_names_only_a_folder_panes_temp_folder() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let env = vec![("TMPDIR".to_string(), "/v/T/".to_string())];
        let folder = s(&["/n", "--pane-exec", "--pane", "3", "--network", "open", "--files", "folder", "--cwd", "/w", "--", "/bin/zsh"]);
        assert_eq!(own_temp(&folder, &env, 41), Some(PathBuf::from("/v/T/nm41")));
        assert_eq!(own_temp(&folder, &[], 41), Some(tmp_dir().join("nm41")), "the broker's own TMPDIR, as the wrapper inherits it");
        for (what, argv) in [
            ("an open pane", s(&["/bin/zsh", "--files", "folder"])),
            ("Everything", s(&["/n", "--pane-exec", "--pane", "3", "--files", "everything", "--", "/bin/zsh"])),
            ("only the program's own arguments", s(&["/n", "--pane-exec", "--pane", "3", "--files", "everything", "--", "x", "--files", "folder"])),
            ("a value, not a flag", s(&["/n", "--pane-exec", "--cwd", "--files", "folder", "x", "--"])),
        ] {
            assert_eq!(own_temp(&argv, &env, 41), None, "{what}");
        }
    }

    #[test]
    fn a_leftover_mux_folder_is_replaced_only_when_it_is_the_users() {
        let base = std::env::temp_dir().join(format!("nt-s5-mux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("nm1")).unwrap();
        std::fs::write(base.join("nm1/old"), "x").unwrap();
        let me = crate::policy::owner_uid();
        fresh_mux(&base.join("nm1"), me).unwrap();
        let m = std::fs::symlink_metadata(base.join("nm1")).unwrap();
        assert_eq!(m.mode() & 0o7777, 0o700);
        assert_eq!(std::fs::read_dir(base.join("nm1")).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>(), ["s"], "emptied, with screen's folder");
        assert_eq!(std::fs::symlink_metadata(base.join("nm1/s")).unwrap().mode() & 0o7777, 0o700);
        std::fs::create_dir_all(base.join("target")).unwrap();
        std::fs::write(base.join("target/keep"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("target"), base.join("nm2")).unwrap();
        assert!(fresh_mux(&base.join("nm2"), me).is_err(), "a link");
        assert!(std::fs::symlink_metadata(base.join("nm2")).unwrap().file_type().is_symlink() && base.join("target/keep").exists(), "the link and its target untouched");
        std::fs::write(base.join("nm3"), "x").unwrap();
        assert!(fresh_mux(&base.join("nm3"), me).is_err(), "a file");
        assert_eq!(std::fs::read_to_string(base.join("nm3")).unwrap(), "x");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn none_reaches_no_tcp() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let d = scratch("none");
        let profile = text(&places(&d), &Files::Everything, &Network::None, &d.join("work"), Path::new("/tmp/none.msock"), None).unwrap();
        let Some(rc) = sandboxed(&profile, "/usr/bin/nc -z -G 3 192.0.2.1 80") else { return };
        assert_ne!(rc, 0, "the internet");
        assert_ne!(sandboxed(&profile, "/usr/bin/nc -z -G 3 example.com 443"), Some(0), "a name");
        assert_eq!(sandboxed(&profile, &format!("/usr/bin/nc -z 127.0.0.1 {port}")), Some(0), "this Mac's own services");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn provider_reaches_only_the_proxy_port() {
        let (a, b) = (std::net::TcpListener::bind("127.0.0.1:0").unwrap(), std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let (proxy, other) = (a.local_addr().unwrap().port(), b.local_addr().unwrap().port());
        let d = scratch("provider");
        let profile = text(&places(&d), &Files::Folder, &Network::Providers(vec!["claude".into()]), &d.join("work"), Path::new("/tmp/none.msock"), Some(proxy)).unwrap();
        let Some(rc) = sandboxed(&profile, &format!("/usr/bin/nc -z 127.0.0.1 {proxy}")) else { return };
        assert_eq!(rc, 0, "the proxy");
        assert_ne!(sandboxed(&profile, &format!("/usr/bin/nc -z 127.0.0.1 {other}")), Some(0), "another port on this Mac");
        assert_ne!(sandboxed(&profile, "/usr/bin/nc -z -G 3 192.0.2.1 80"), Some(0), "the internet");
        let _ = std::fs::remove_dir_all(&d);
    }
}
