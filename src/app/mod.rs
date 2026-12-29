//! Application state and the event loop.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;

use crate::config::Config;
use crate::keys::{global_label, global_of, Bind, KeyAction, KeyActionName};
use crate::layout::{Dir, Layout, Nav, PaneId};
use crate::mouse::Router;
use crate::pty::Pty;
use crate::render::{pick_theme, Theme};
use crate::session::{PaneSnapshot, Saver, SpaceSnapshot, TabSnapshot, WorkspaceSnapshot};
use crate::term::{AgentState, Term};

pub const CFG_BROKEN: &str = "config.json does not parse; nerd keeps the last good settings and does not write the file until it parses";

mod commands;
mod cut;
mod deliver;
mod editor;
mod editing;
mod find;
mod finding;
mod input;
mod lifecycle;
mod mail;
mod model;
mod release;
mod remote;
#[cfg(test)]
pub(crate) mod snapshots;

pub use commands::*;
pub use lifecycle::*;
pub use mail::*;
pub use model::*;
pub use release::*;
pub use remote::*;
pub(crate) use editing::EDIT_KEYS;

/// Where the keys go. Panes are the default; the rest are reached with control and an arrow,
/// and `esc` comes back. Overlays and the search bar sit on top of this rather than in it:
/// they are modes, not places on the screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Focus {
    #[default]
    Panes,
    Sidebar,
    Tabs,
    /// The file tree, or its preview; which of the two is the tree's own business.
    Tree,
    /// The editor the file block shows: keys, paste and the pane's search reach it as they reach a pane.
    Content,
    /// nerd's own editor, in the block's content part: keys and pastes go to its text and never to a pane.
    Edit,
}

/// A row of the sidebar the keys can sit on. Spaces and panes are drawn in one list, so the
/// keys walk one list too, in the order the rows appear on screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SidebarSel {
    Space(usize),
    Pane(PaneId),
}

/// A card that opens a window of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum More {
    /// A new build waits on disk: the update window.
    Update,
    /// This build just took over: what it brought.
    Updated,
    /// The daily check found a newer release: its window.
    Release,
    /// A confirmed resume line changed: the window that confirms it.
    Resume,
}

pub struct App {
    pub cfg: Config,
    pub theme: Theme,
    /// The dark theme was picked: colours from the config may move its ground anywhere.
    pub theme_dark: bool,
    pub spaces: Vec<Space>,
    pub active: usize,
    pub router: Router,
    pub saver: Saver,
    pub sidebar: bool,
    /// Screen size from the last frame: menus need to know where they fit.
    pub screen: Rect,
    /// The open menu or input field. While it's open, input goes to it, not the pane.
    pub overlay: Overlay,
    /// Current mouse selection, if any. Lives until the next click.
    pub selection: Option<crate::select::Selection>,
    /// Word-drag anchor after a double-click: the selection grows whole words from here.
    word_anchor: Option<((u16, u16), (u16, u16))>,
    /// The line of a triple-click: a drag after it grows whole lines at a time.
    line_anchor: Option<u16>,
    /// The pane whose program got the last button press: only it gets the drag and the release that follow.
    pane_press: Option<PaneId>,
    /// Collapsed worktree groups, keyed by shared `.git` directory.
    pub collapsed_groups: HashSet<PathBuf>,
    /// Who reports `blocked`/`done` for panes out of focus.
    notifier: crate::notify::Notifier,
    /// Search within a pane: which one and what we're looking for. While open, keys belong to it.
    pub search: Option<(PaneId, crate::search::Search)>,
    search_at: Instant,
    /// When the branches, and the tree's marks, were last asked of git.
    git_at: Instant,
    /// When width was dragged: write to config after a pause.
    cfg_save_pending: Option<Instant>,
    /// Mtime of the config as we last wrote or read it, so an edit made outside nerd is noticed.
    cfg_mtime: Option<std::time::SystemTime>,
    cfg_poll_at: Instant,
    /// When plugins.lock and plugins-off.json last changed, as last seen.
    plugins_seen: [Option<std::time::SystemTime>; 2],
    /// Each pinned plugin's commit as last seen: new code under the same manifest restarts it too.
    plugins_commits: HashMap<String, String>,
    /// The Plugins window opens again with this plugin chosen once its remove question is answered.
    pub plugins_back: Option<String>,
    /// The Servers window under a dialog or prompt it opened, shown again once that is answered.
    servers_back: Option<crate::server_list::ServerList>,
    /// Lists, stops, updates and removes other servers for the Servers window, off the loop.
    servers: crate::worker::Worker<crate::server_list::Job, crate::server_list::Found>,
    /// The git fetch the Plugins window started, while it runs and after it failed.
    pub plugin_job: Option<crate::plugin_list::Job>,
    /// Plugins a pane staged that the Plugins window has asked about.
    plugins_asked: HashSet<String>,
    /// config.json did not parse: the last good settings stay and nothing writes the file.
    pub cfg_broken: bool,
    /// Which area has the keys. The tree is visible even when it does not.
    pub focus: Focus,
    /// The prefix chord was pressed and the next key is its second half; the top row says so.
    pub prefix: bool,
    /// The sidebar row the keys are on, while the sidebar has them.
    pub sidebar_sel: Option<SidebarSel>,
    /// The editors nerd started and their channels.
    editors: editor::Editors,
    /// Shells put in place of a space's last pane, and when: one that leaves at once is not replaced again.
    shells_in_place: HashMap<PaneId, Instant>,
    /// What the last frame drew where; draw writes it, the mouse and the keys read it.
    pub view: ViewState,
    /// What git says about each space's folder; the draw only reads it.
    pub repos: HashMap<PathBuf, Repo>,
    /// Message at the bottom of the screen: what went wrong.
    pub notice: Option<String>,
    /// Neutral message ("copied"): not an error, no need to color it. It goes by itself, a long one later (`toast_time`).
    pub toast: Option<String>,
    /// Cards that no key and no time takes away, one per matter, the last one shown while no notice or toast is: what a run
    /// in the background does (None), until it ends, and messages with "… more", until each is opened or closed with ×.
    standing: Vec<(String, Option<More>)>,
    /// When a card last went, by its × or by itself.
    card_closed: Option<Instant>,
    /// The toast on screen and since when.
    toast_since: Option<(String, Instant)>,
    /// Bytes for the client terminal, bypassing the frame (OSC 52). The daemon picks them up.
    pub to_client: Vec<u8>,
    /// The pointer shape last sent to the screen client; empty: none yet.
    pub pointer: String,
    /// Debug tracing to the log (NERD_TRACE).
    pub trace: bool,
    /// The client terminal answered the Kitty graphics query.
    pub graphics: bool,
    /// A client terminal reply (OSC/DCS/APC) arriving as keys: how much has been swallowed so far, for the log.
    reply: Option<(Instant, String)>,
    pub next_id: PaneId,
    /// Rung by every pane's reader; the daemon puts its own in before any pane starts.
    pub bell: crate::bell::Bell,
    /// Panes whose process left, and until when their last output may still come.
    exits: Vec<(PaneId, Instant)>,
    /// How each of those left, for the line that closes it.
    exit_how: HashMap<PaneId, String>,
    pub dirty: bool,
    /// Detach this client, and the log line that says why.
    pub quit: Option<&'static str>,
    /// The human asked for the new build: the daemon hands over and execs.
    pub upgrade: bool,
    /// The human chose Disconnect everyone: the daemon ends this client and every waiting socket.
    pub disconnect_all: bool,
    /// The human chose Stop this server: the daemon ends its loop as `nerd --stop` does.
    pub stop_server: bool,
    /// The daemon's sockets that have not attached yet, counted in that dialog.
    pub waiting: crate::transport::Waiting,
    /// A newer binary sits at the daemon's path; shown until the swap.
    pub update_available: bool,
    /// When a frame last went out to move the sidebar's wait times on.
    wait_tick: Instant,
    /// Agents whose subagent list the human opened in the sidebar.
    pub subagents_open: std::collections::HashSet<PaneId>,
    /// A subagent's run, shown as a section of its agent's pane until closed or the pane goes.
    pub run: Option<crate::run::Run>,
    /// The section was opened or clicked last: Esc closes it rather than reaching the pane.
    run_keys: bool,
    /// The section takes the whole screen, as the file tree does.
    pub run_zoom: bool,
    /// Each pane's section width, once its seam was dragged; for this session only.
    pub run_widths: HashMap<PaneId, u16>,
    /// This server's state lives where a plain `nerd --resume` looks for it, so a window
    /// opened from here can reach it. Read once: the environment does not change under us.
    default_state_root: bool,
    /// The client already offered a window outside tmux; one offer per client.
    offered: Option<u64>,
    /// The `open` process started by the offer, until a client attaches or the wait runs out.
    pub opening: Option<Opening>,
    /// When a forced quit's signal last came.
    word: Option<cut::Word>,
    /// The pane of the space a failed spawn opened in place of the last one.
    fresh: Option<PaneId>,
    /// Its version line, as printed by `nerd --version`, for the dialog.
    pub update_info: String,
    /// What that build brings over this one, as rows for the update window.
    pub update_changes: Vec<Vec<String>>,
    /// The human skipped that build: no card and no mark for it.
    pub update_skipped: bool,
    /// The release check or install the broker runs for this server: its exec id and who asked.
    pub release_job: Option<(usize, ReleaseAsk)>,
    /// The broker that runs it.
    pub release_broker: Option<std::sync::Arc<crate::broker::Broker>>,
    /// The newer release the last check found, neither installed nor skipped: its card's window and the menu's mark.
    pub release_found: Option<crate::release::Found>,
    /// The release window last shown offered Homebrew's upgrade, not install.sh's: a skipped release is not in `release_found`.
    release_brew: bool,
    /// The end of the run may have gone to nobody, in an update: its answer file is looked for.
    pub release_unheard: bool,
    /// When the daily check was last looked at.
    release_at: Instant,
    /// The first-start question waits for this window's first dialog to close.
    release_ask: bool,
    /// After an update: what this build brought over the one before; None when that build did not say which it was.
    pub updated_changes: Option<Vec<Vec<String>>>,
    /// Said once per server start, when no other message shows: a confirmed resume line changed.
    resume_told: Option<String>,
    /// Clients attached since the server started, newest first.
    pub clients: Vec<crate::clients::ClientRecord>,
    /// The attached client's id: a takeover reads the caps of the one it replaces.
    pub client: u64,
    /// What the attached client can do.
    pub caps: crate::proto::ClientCaps,
    /// The machine Connect to... asked the client about, and until when an answer counts.
    remote_ask: Option<(String, Instant)>,
    /// What runs in each pane, from the process table, and what its agent's hook wrote.
    probe: crate::worker::Worker<Vec<ProbeAsk>, Vec<Probed>>,
    probed_at: Instant,
    /// Tails the open run's transcript on the probe's tick.
    transcripts: crate::worker::Worker<crate::transcript::Ask, crate::transcript::Found>,
    git: crate::worker::Worker<GitAsk, GitFound>,
    /// Loads the tree's preview and makes what its images need.
    preview: crate::worker::Worker<PreviewAsk, PreviewFound>,
    pub plugins: crate::plugins::Plugins,
    /// The built-in sources run; tests that must draw exactly what master drew leave them off.
    pub builtins: bool,
    /// The menu bar's time, or its date and time, drawn at the right of the top row.
    pub clock: String,
    /// The minute (or second) and the form the clock was last written for; it is written again only when one changes.
    clock_key: Option<(i64, crate::config::Clock, bool)>,
    /// The battery's charge before the clock, None when off or with no battery.
    pub battery: Option<crate::battery::Charge>,
    /// When the pointer last moved over the battery: its details show under it for `HOVER`.
    pub battery_hover: Option<Instant>,
    /// The critical charge was told once; told again only after the battery left it.
    battery_warned: bool,
    /// The view of its previews the user chose last, per plugin: asked for again with every file.
    preview_modes: HashMap<String, String>,
    /// The number the next preview request of a plugin or a public built-in takes.
    preview_req: u64,
    /// Comments of Review changes not sent yet, per pane: they outlive the window, not the server.
    pub(crate) reviews: HashMap<PaneId, Vec<crate::review::Comment>>,
    review_req: u64,
    /// The Review changes list's width as its divider was last dragged; it outlives the window, not the server.
    review_width: Option<u16>,
    /// Messages between agents: the live records and what delivery keeps.
    pub mail: MailState,
    /// A window attached from inside one of this server's panes.
    pub client_inside: bool,
    /// The files nerd's own editor holds, by their resolved path: one per file, whatever shows it.
    pub(crate) edits: HashMap<PathBuf, crate::edit::Buffer>,
    /// Writes those files off the loop.
    saves: crate::worker::Worker<crate::edit::Save, editing::Saved>,
    /// What the editor's status line says of a file for now: a save's outcome, until when (None: until the next act).
    edit_said: Option<(PathBuf, String, Option<Instant>)>,
    /// The editor's last click, for a double and a triple one, and a drag it began.
    edit_click: Option<(crate::edit::Pos, Instant, u8)>,
    edit_drag: bool,
    /// The bar of Find, Replace and Go to line, and the matches it found.
    edit_find: Option<finding::Finder>,
    pub(crate) edit_hits: finding::Hits,
    /// When the shown file was last looked at on disk.
    edit_looked: Instant,
    /// The window that follows the dialog just answered, as Update's follows the unsaved files' Save all.
    then: Option<Overlay>,
}

/// A space's folder as git sees it: the group key never changes for a folder, the branch does.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Repo {
    /// Checkouts of one repository share it, which is how the sidebar groups them.
    pub key: Option<PathBuf>,
    /// The main checkout, not a linked worktree: it heads its group.
    pub main: bool,
    pub branch: Option<String>,
}

/// The last frame's geometry and what it still owes the terminal: written only by draw.
#[derive(Default)]
pub struct ViewState {
    pub hits: crate::mouse::Hits,
    /// Where the logo image stands on the client's screen, in which theme and from which raster: (x, y, dark, height). None: not shown.
    pub logo_at: Option<(u16, u16, bool, u16)>,
    /// Where the tree's rows were in the last frame, for mouse routing; None while it is folded.
    pub tree_rect: Option<Rect>,
    /// The frame around both halves: the title row carries □ and ×, so the mouse is routed by it.
    pub tree_frame: Option<Rect>,
    /// The preview, beside the tree on its outer side or under it, if it fit.
    pub preview_rect: Option<Rect>,
    /// The block's content part while it shows an editor: inside the frame, yet the editor's, not the tree's.
    pub content_rect: Option<Rect>,
    /// nerd's own editor in the preview's place: its text rows and its status line.
    pub edit_rect: Option<Rect>,
    /// The screen row of its caret, or of its search field's, while it has the keys.
    pub edit_caret: Option<u16>,
    /// The buttons of the bar over its text, while its file changed or went on disk.
    pub edit_bar: Vec<(Rect, Action)>,
    pub tree: crate::tree::TreeView,
    /// The shown space as (index, number of spaces) when `tree` last synced: another one drops the preview's selection.
    pub tree_space: (usize, usize),
    /// The subagent section's place and buttons.
    pub run: crate::run::RunView,
    /// Where the open dialog put its rows and buttons.
    pub dialog: DialogView,
    /// The sidebar's needs-you rows for mail, by message id: a click opens Messages on it.
    pub sidebar_mail: Vec<(Rect, String)>,
    /// Rows of the sidebar's spaces list scrolled off its top.
    pub sidebar_scroll: u16,
    /// The keys moved the sidebar's selection: the next frame brings its row into view.
    pub sidebar_reveal: bool,
    /// Every row of the spaces list in drawing order, the ones out of view included.
    pub sidebar_order: Vec<SidebarSel>,
}

/// Tabs in one space: as many as the number keys switch to.
pub const MAX_TABS: usize = 9;

/// A dialog's rows and buttons from the last frame, for its mouse; each dialog fills what it has.
#[derive(Default)]
pub struct DialogView {
    /// A confirm's buttons, or a picker's rows.
    pub rects: Vec<Rect>,
    /// Rows with what each one stands for.
    pub rows: Vec<(Rect, usize)>,
    /// Where the open panel put its rows and close button: Session history or a plugin's.
    pub panel: crate::panel::Drawn,
    /// The Messages window: cards, headers, lines and buttons.
    pub messages: crate::messages::Drawn<crate::messages::Click>,
    /// The Isolation and Accounts windows.
    pub isolation: crate::messages::Drawn<crate::isolation_ui::Click>,
    pub find: crate::find::Drawn,
    pub review: crate::messages::Drawn<crate::review::Click>,
}

impl App {
    #[cfg(test)]
    pub fn new(cfg: Config) -> Self {
        Self { builtins: false, ..Self::with_bell(cfg, crate::bell::new().0) }
    }

    /// `bell` is the loop's: every pane's reader and every worker rings it.
    pub fn with_bell(cfg: Config, bell: crate::bell::Bell) -> Self {
        let (theme, theme_dark) = pick_theme(&cfg, None);
        Self {
            theme,
            theme_dark,
            sidebar: cfg.sidebar_visible,
            screen: Rect::new(0, 0, 80, 24),
            overlay: Overlay::None,
            selection: None,
            notice: None,
            toast: None,
            to_client: Vec::new(),
            pointer: String::new(),
            trace: false,
            graphics: false,
            reply: None,
            word_anchor: None,
            line_anchor: None,
            pane_press: None,
            collapsed_groups: HashSet::new(),
            notifier: crate::notify::Notifier::new(),
            search: None,
            prefix: false,
            search_at: Instant::now(),
            git_at: Instant::now(),
            cfg_save_pending: None,
            cfg_mtime: crate::config::mtime(),
            cfg_poll_at: Instant::now(),
            standing: Vec::new(),
            card_closed: None,
            toast_since: None,
            plugins_seen: crate::install::seen(),
            plugins_commits: crate::install::commits(),
            plugins_asked: HashSet::new(),
            plugins_back: None,
            servers_back: None,
            servers: crate::worker::Worker::spawn("servers", bell.clone(), crate::server_list::work, crate::server_list::failed),
            plugin_job: None,
            cfg_broken: false,
            focus: Focus::default(),
            sidebar_sel: None,
            editors: editor::Editors::new(),
            shells_in_place: HashMap::new(),
            view: ViewState::default(),
            repos: HashMap::new(),
            router: Router::new(),
            saver: Saver::new(),
            cfg,
            spaces: Vec::new(),
            active: 0,
            next_id: 1,
            probe: crate::worker::Worker::spawn("probe", bell.clone(), probe_work, |_| None),
            probed_at: Instant::now() - Duration::from_secs(1),
            transcripts: crate::worker::Worker::spawn("transcript", bell.clone(), crate::transcript::work, |_| None),
            git: crate::worker::Worker::spawn("git", bell.clone(), git_work, git_failed),
            preview: crate::worker::Worker::spawn("preview", bell.clone(), preview_work(), preview_failed),
            saves: crate::worker::Worker::spawn("save", bell.clone(), editing::save_work, editing::save_failed),
            plugins: crate::plugins::Plugins::default(),
            builtins: true,
            clock: String::new(),
            clock_key: None,
            battery: None,
            battery_hover: None,
            battery_warned: false,
            preview_modes: HashMap::new(),
            preview_req: 0,
            reviews: HashMap::new(),
            review_req: 0,
            review_width: None,
            bell,
            exits: Vec::new(),
            exit_how: HashMap::new(),
            dirty: true,
            quit: None,
            upgrade: false,
            disconnect_all: false,
            stop_server: false,
            waiting: Default::default(),
            update_available: false,
            wait_tick: Instant::now(),
            subagents_open: std::collections::HashSet::new(),
            run: None,
            run_keys: false,
            run_zoom: false,
            run_widths: HashMap::new(),
            default_state_root: std::env::var_os("NERD_SOCKET").is_none() && std::env::var_os("NERD_STATE_DIR").is_none(),
            offered: None,
            opening: None,
            word: None,
            fresh: None,
            update_info: String::new(),
            update_changes: Vec::new(),
            update_skipped: false,
            release_job: None,
            release_broker: None,
            release_found: None,
            release_brew: false,
            release_unheard: false,
            release_at: Instant::now() - RELEASE_EVERY,
            release_ask: false,
            updated_changes: None,
            resume_told: None,
            clients: Vec::new(),
            client: 0,
            caps: Default::default(),
            remote_ask: None,
            mail: MailState::default(),
            client_inside: false,
            edits: HashMap::new(),
            edit_said: None,
            edit_click: None,
            edit_drag: false,
            edit_find: None,
            edit_hits: Default::default(),
            edit_looked: Instant::now(),
            then: None,
        }
    }

    /// Brings pty sizes in line with the layout; the process redraws itself, so no replay is needed.
    pub fn sync_sizes(&mut self, a: &crate::ui::Areas) {
        let mut geometry = self.pane_geometry(a.panes);
        geometry.extend(self.block_geometry(a.content));
        for g in geometry {
            if let Some(p) = self.shown_pane_mut(g.id)
                && (g.text.width != p.pty.cols || g.text.height != p.pty.rows) {
                    p.pty.resize(g.text.width, g.text.height);
                    p.term.resize(g.text.width, g.text.height);
                }
        }
    }

    /// Where the block's editors are in its content part `slot`, and how much text space each has. Apart from
    /// `pane_geometry`: they have no frames, and the work panes' borders and sizes never count them.
    pub fn block_geometry(&mut self, slot: Option<Rect>) -> Vec<PaneGeometry> {
        let scrollbar = self.cfg.scrollbar;
        let (Some(slot), Some(files)) = (slot, self.files_mut()) else { return Vec::new() };
        let Some(layout) = files.editors.layout.as_ref() else { return Vec::new() };
        layout
            .panes(slot, 1)
            .into_iter()
            .filter_map(|pr| {
                let p = files.editors.panes.get_mut(&pr.id)?;
                let (offset, above, alt) = p.term.history();
                let show = scrollbar && crate::render::has_scrollback(offset, above, alt);
                Some(PaneGeometry { id: pr.id, rect: pr.rect, inner: pr.rect, text: crate::render::content_area(pr.rect, scrollbar), scrollbar: show.then_some((offset, above)) })
            })
            .collect()
    }

    /// Where each pane is and how much text space it has. Sizing and drawing share
    /// this one computation, or the process and the screen could disagree on width.
    pub fn pane_geometry(&mut self, area: Rect) -> Vec<PaneGeometry> {
        let gap = self.cfg.pane_gap;
        let mode = self.cfg.pane_border;
        let scrollbar = self.cfg.scrollbar;
        let Some(tab) = self.space_mut().and_then(Space::tab_mut) else { return Vec::new() };
        let placed = tab.layout.panes(area, gap);
        let count = placed.len();
        placed
            .into_iter()
            .filter_map(|pr| {
                let p = tab.panes.get_mut(&pr.id)?;
                let inner = crate::render::pane_inner(pr.rect, mode, count);
                let (offset, above, alt) = p.term.history();
                let show = scrollbar && crate::render::has_scrollback(offset, above, alt);
                Some(PaneGeometry {
                    id: pr.id,
                    rect: pr.rect,
                    inner,
                    // The scrollbar column stays reserved when enabled, or its appearing/disappearing would resize the process (SIGWINCH).
                    text: crate::render::content_area(inner, scrollbar),
                    scrollbar: show.then_some((offset, above)),
                })
            })
            .collect()
    }

    /// Where the panes are drawn: the screen less the sidebar and whatever the file block took, on either side.
    /// Navigation between panes is relative, so only the proportions matter.
    fn pane_area(&self) -> Rect {
        let p = crate::ui::areas(self, self.screen).panes;
        Rect { width: p.width.max(1), height: p.height.max(1), ..p }
    }

    /// The theme follows the setting, and in auto mode the appearance the client reported.
    pub fn apply_theme(&mut self) {
        let was = self.theme_dark;
        (self.theme, self.theme_dark) = pick_theme(&self.cfg, self.caps.dark);
        // programs that asked (mode 2031) hear that the theme turned, and ask again for its colours
        if was != self.theme_dark {
            let report = crate::term::theme_report(self.theme_dark);
            for p in self.all_panes_mut() {
                if p.term.theme_notify {
                    p.pty.reply(&report);
                }
            }
        }
        // the terminal's own background takes our ground, so its window padding frames nothing in another colour
        if let ratatui::style::Color::Rgb(r, g, b) = self.theme.ground {
            self.to_client.extend(format!("\x1b]11;#{r:02x}{g:02x}{b:02x}\x07").as_bytes());
        }
        self.dirty = true;
    }

    /// A setting was changed on screen: written to file immediately, so a restart doesn't lose it.
    /// The client's screen no longer shows our images: a new client, or a cleared screen.
    pub fn images_lost(&mut self) {
        if self.view.logo_at.take().is_some() {
            self.to_client.extend(crate::preview::clear_image_bytes(crate::ui::LOGO_ID));
        }
        self.view.tree.forget_image();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, TmuxOffer};

    fn inside_tmux(offer: TmuxOffer) -> App {
        let mut app = App::new(Config { tmux: offer, ..Config::default() });
        app.caps.mux = true;
        app.caps.terminal = Some(std::path::PathBuf::from("/Applications/Ghostty.app"));
        // A test server may be told to live elsewhere; the offer itself is what is under test.
        app.default_state_root = true;
        // A server of its own to name, not the NERD_INSTANCE a test run inherits from a nerd pane and lacks elsewhere.
        crate::session::tests::INSTANCE.set(Some("1".into()));
        app
    }

    #[test]
    fn a_config_that_does_not_parse_is_never_overwritten() {
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let good = r#"{"sidebar_width": 33}"#;
            std::fs::write(&path, good).unwrap();
            let mut app = App::new(crate::config::load_or_init());
            let broken = "{ not json";
            std::fs::write(&path, broken).unwrap();
            app.reload_cfg();
            assert!(app.cfg_broken);
            assert_eq!(app.notice.as_deref(), Some(CFG_BROKEN));
            assert_eq!(app.cfg.sidebar_width, 33, "the last good settings stay");
            app.cfg.tree_width = 40;
            app.config_changed();
            app.toggle_wrap();
            app.save_cfg_soon();
            app.cfg_save_pending = Some(Instant::now() - Duration::from_secs(1));
            app.tick_cfg();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
            assert_eq!(app.cfg.sidebar_width, 33);

            std::fs::write(&path, r#"{"sidebar_width": 35}"#).unwrap();
            app.reload_cfg();
            assert!(!app.cfg_broken && app.notice.is_none());
            assert_eq!(app.cfg.sidebar_width, 35);
            app.toggle_wrap();
            assert!(std::fs::read_to_string(&path).unwrap().contains("\"preview_wrap\""), "a change saves again");
        });
    }

    #[test]
    fn a_config_with_odd_bytes_survives_the_reload_tick_and_a_setting_change() {
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut app = App::new(Config::default());
            let bytes = b"{\"sidebar_width\": 33, \"x\": \"\xff\"}";
            std::fs::write(&path, bytes).unwrap();
            app.cfg_poll_at = Instant::now() - Duration::from_secs(2);
            app.cfg_mtime = None;
            app.tick_cfg();
            assert!(app.cfg_broken, "the tick saw the file and could not read it");
            app.toggle_sidebar();
            app.cfg_save_pending = Some(Instant::now() - Duration::from_secs(1));
            app.tick_cfg();
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        });
    }

    #[test]
    fn an_edit_made_before_the_debounced_save_is_kept() {
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut app = App::new(Config::default());
            app.toggle_sidebar();
            app.cfg_save_pending = Some(Instant::now() - Duration::from_secs(1));
            app.tick_cfg();
            let edit = r#"{"sidebar_width": 41}"#;
            std::fs::write(&path, edit).unwrap();
            let later = std::time::SystemTime::now() + Duration::from_secs(5);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
            app.toggle_sidebar();
            app.cfg_save_pending = Some(Instant::now() - Duration::from_secs(1));
            app.tick_cfg();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), edit, "the editor's file is not overwritten");
            assert_eq!(app.cfg.sidebar_width, 41, "and it is loaded");
            app.toggle_wrap();
            assert!(std::fs::read_to_string(&path).unwrap().contains("\"sidebar_width\": 41"), "the next change saves on top of it");
        });
    }

    #[test]
    fn a_server_started_from_a_broken_config_does_not_write_it() {
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{ not json").unwrap();
            let (cfg, broken) = crate::config::load_checked();
            let mut app = App::new(cfg);
            assert!(broken);
            app.mark_cfg_broken();
            app.toggle_wrap();
            app.cfg_save_pending = Some(Instant::now() - Duration::from_secs(1));
            app.tick_cfg();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        });
    }

    #[test]
    fn the_sidebar_toggle_is_saved_through_the_debounce_and_never_over_a_broken_file() {
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut app = App::new(Config::default());
            app.toggle_sidebar();
            assert!(!app.sidebar && !app.cfg.sidebar_visible);
            assert!(!path.exists(), "nothing is written until the debounce runs out");
            app.tick_cfg();
            assert!(!path.exists(), "half a second of quiet has not passed");
            app.cfg_save_pending = Some(Instant::now() - Duration::from_secs(1));
            app.tick_cfg();
            assert!(std::fs::read_to_string(&path).unwrap().contains("\"sidebar_visible\": false"));

            let broken = "{ not json";
            std::fs::write(&path, broken).unwrap();
            app.mark_cfg_broken();
            app.toggle_sidebar();
            app.cfg_save_pending = Some(Instant::now() - Duration::from_secs(1));
            app.tick_cfg();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        });
    }

    #[test]
    fn menu_and_key_toggle_the_sidebar_through_one_function() {
        let mut app = with_one_space();
        let shown = app.sidebar;
        app.run_action(Action::ToggleSidebar, &MenuCtx::Global);
        assert_eq!((app.sidebar, app.cfg.sidebar_visible), (!shown, !shown));
        assert!(app.cfg_save_pending.is_some());
        app.cfg_save_pending = None;
        app.key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
        assert_eq!((app.sidebar, app.cfg.sidebar_visible), (shown, shown));
        assert!(app.cfg_save_pending.is_some());
    }

    #[test]
    fn a_terminal_preset_is_shown_then_applied_and_undone_from_settings() {
        crate::config::tests::with_temp_home(|| {
            let mut app = with_one_space();
            let open = |app: &mut App| {
                app.overlay = app.settings_outcome(crate::settings::Settings::new(&app.cfg), crate::settings::SettingsOutcome::Preset);
                let Overlay::Picker(_, pick) = std::mem::replace(&mut app.overlay, Overlay::None) else { panic!("a list of terminals") };
                app.overlay = app.picked(1, pick);
            };
            open(&mut app);
            let Overlay::Confirm(c, Pending::Preset(crate::presets::Terminal::Kitty, steps, false)) = &app.overlay else { panic!("kitty, to apply") };
            let lines = c.body_lines(200);
            assert!(lines.iter().any(|l| l.contains("include ")), "the line added to kitty.conf is shown: {lines:?}");
            let steps = steps.clone();
            app.overlay = Overlay::None;
            assert!(!crate::presets::applied(crate::presets::Terminal::Kitty), "nothing before the button");
            app.client_inside = true;
            app.perform(Pending::Preset(crate::presets::Terminal::Kitty, steps.clone(), false));
            assert_eq!(app.notice.take().as_deref(), Some(INSIDE_REFUSED));
            assert!(!crate::presets::applied(crate::presets::Terminal::Kitty), "refused from a window inside a pane");
            app.client_inside = false;
            app.perform(Pending::Preset(crate::presets::Terminal::Kitty, steps, false));
            assert!(crate::presets::applied(crate::presets::Terminal::Kitty));
            open(&mut app);
            let Overlay::Confirm(_, what @ Pending::Preset(_, _, true)) = std::mem::replace(&mut app.overlay, Overlay::None) else { panic!("applied: the window offers undo") };
            app.perform(what);
            assert!(!crate::presets::applied(crate::presets::Terminal::Kitty));

            app.caps.bye = true;
            app.overlay = app.preset_picker();
            assert!(matches!(app.overlay, Overlay::None) && app.notice.as_deref().is_some_and(|n| n.contains("nerd --preset")), "a window from another Mac is sent to the command there");
        });
    }

    #[test]
    fn a_terminal_preset_is_picked_and_applied_by_clicks_alone() {
        use crossterm::event::{MouseButton, MouseEventKind};
        crate::config::tests::with_temp_home(|| {
            let mut app = with_one_space();
            let tap = |app: &mut App, r: Rect| {
                mouse_at(app, MouseEventKind::Down(MouseButton::Left), (r.x + 1, r.y));
                mouse_at(app, MouseEventKind::Up(MouseButton::Left), (r.x + 1, r.y));
            };
            let mut s = crate::settings::Settings::new(&app.cfg);
            s.choose("Terminal preset…");
            app.overlay = Overlay::Settings(s);
            let y = screen(&mut app).lines().position(|l| l.contains("Terminal preset…")).expect("the row drawn") as u16;
            let r = app.view.dialog.rows.iter().find(|(r, _)| r.y == y).expect("a row there").0;
            tap(&mut app, r);
            assert!(matches!(&app.overlay, Overlay::Picker(p, _) if p.title == "Terminal preset"), "a click opens the list of terminals");
            screen(&mut app);
            let kitty = crate::presets::ALL.iter().position(|t| *t == crate::presets::Terminal::Kitty).unwrap();
            let r = app.view.dialog.rects[kitty];
            tap(&mut app, r);
            assert!(matches!(&app.overlay, Overlay::Confirm(_, Pending::Preset(crate::presets::Terminal::Kitty, _, false))), "a click on a row opens it");
            click_yes(&mut app);
            assert!(crate::presets::applied(crate::presets::Terminal::Kitty), "the button applies it");
        });
    }

    #[test]
    fn a_wezterm_config_nerd_does_not_edit_gets_the_line_shown_whole_and_copied_not_applied() {
        crate::config::tests::with_temp_home(|| {
            let mine = crate::config::home_dir().join(".wezterm.lua");
            std::fs::write(&mine, "return { font_size = 13 }\n").unwrap();
            let mut app = with_one_space();
            let wezterm = crate::presets::ALL.iter().position(|t| *t == crate::presets::Terminal::Wezterm).unwrap();
            app.overlay = app.picked(wezterm, Pick::Preset);
            let Overlay::Confirm(c, what @ Pending::Preset(_, _, false)) = std::mem::replace(&mut app.overlay, Overlay::None) else { panic!("the WezTerm window") };
            let (_, line) = crate::presets::needs_line(match &what {
                Pending::Preset(_, s, _) => s,
                _ => unreachable!(),
            })
            .unwrap();
            assert!(c.body.contains("WezTerm needs one line from you") && c.body.ends_with(&line), "the line, whole: {}", c.body);
            assert!(c.body_lines(40).join(" ").contains("if ok then nerd(config) end"), "shown on a narrow window too");
            app.to_client.clear();
            app.perform(what);
            assert!(String::from_utf8_lossy(&app.to_client).starts_with("\x1b]52;c;"), "the button copies the line");
            assert!(app.toast.as_deref().is_some_and(|t| t.contains("not applied yet")), "{:?}", app.toast);
            assert!(!crate::presets::applied(crate::presets::Terminal::Wezterm));
            assert_eq!(crate::presets::status(crate::presets::Terminal::Wezterm), "needs your line");
            assert_eq!(std::fs::read_to_string(&mine).unwrap(), "return { font_size = 13 }\n", "the config is not touched");
        });
    }

    #[test]
    fn a_hooked_agent_is_unhooked_through_a_red_confirmation() {
        crate::config::tests::with_temp_home(|| {
            crate::session::tests::with_temp_state_dir("unhook", || {
                let home = crate::paths::home().unwrap();
                std::fs::create_dir_all(home.join(".gemini")).unwrap();
                crate::hook::install_all().unwrap();
                assert!(crate::hook::is_installed());
                let press = |app: &mut App, code| app.key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE));
                let mut app = with_one_space();
                let open_hook_item = |app: &mut App| {
                    app.overlay = Overlay::Settings(crate::settings::Settings::new(&app.cfg));
                    // the hook is the row above the last one
                    press(app, KeyCode::Up);
                    press(app, KeyCode::Up);
                    press(app, KeyCode::Enter);
                };
                open_hook_item(&mut app);
                let Overlay::Confirm(c, Pending::RemoveHook) = &app.overlay else { panic!("the row asks first") };
                assert!(c.danger, "red");
                let lines = c.body_lines(80);
                assert!(lines.iter().any(|l| l.contains("Gemini CLI") && l.contains("~/.gemini/settings.json")), "{lines:?}");
                assert!(lines.iter().any(|l| l.contains("keep calling the hook until they restart")), "{lines:?}");
                press(&mut app, KeyCode::Esc);
                assert!(crate::hook::is_installed(), "cancel removes nothing");

                open_hook_item(&mut app);
                press(&mut app, KeyCode::Enter);
                assert!(matches!(app.overlay, Overlay::None));
                assert!(!crate::hook::is_installed());
                assert_eq!(app.toast.as_deref(), Some("hooks removed from Gemini CLI"));
                assert_eq!(crate::settings::Settings::new(&app.cfg).hook_row_value(), "not installed");
            });
        });
    }

    #[test]
    fn a_changed_resume_line_is_confirmed_from_the_hook_item_and_nothing_else_changes() {
        use crossterm::event::{MouseButton, MouseEventKind};
        crate::agents::with_aide("confirm-resume", |home| {
            let hooks = std::fs::read(home.join(".aide/hooks.json")).unwrap();
            crate::agents::aide_line_changed();
            let aide = crate::agents::get("aide").unwrap();
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 100, 40);
            let open = |app: &mut App| {
                let mut s = crate::settings::Settings::new(&app.cfg);
                s.choose("Agent hooks");
                app.overlay = Overlay::Settings(s);
                let shown = screen(app);
                let y = shown.lines().position(|l| l.contains("Agent hooks")).expect("the row drawn") as u16;
                (shown.lines().nth(y as usize).unwrap_or_default().to_string(), app.view.dialog.rows.iter().find(|(r, _)| r.y == y).expect("a row there").0)
            };
            let (line, r) = open(&mut app);
            assert!(line.contains("a resume line changed, confirm"), "{line}");
            assert_eq!(app.pointer_at(app.screen, r.x + 2, r.y), crate::pointer::POINTER, "the item shows the hand");

            app.client_inside = true;
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (r.x + 2, r.y));
            assert!(matches!(app.overlay, Overlay::Settings(_)) && screen(&mut app).contains("Not from a window inside a pane"), "not from a window inside a pane");
            app.client_inside = false;

            let (_, r) = open(&mut app);
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (r.x + 2, r.y));
            let Overlay::Confirm(c, _) = &app.overlay else { panic!("a click opens the confirmation") };
            assert!(c.body_lines(80).iter().any(|l| l.contains("Aide") && l.contains("aide --resume <id>")), "{:?}", c.body_lines(80));
            assert_eq!(c.title, "Confirm the resume line", "nothing is installed: the title says what it is");
            let shown = screen(&mut app);
            assert!(shown.contains("The resume line of this agent changed since you confirmed it") && shown.contains("[Enter] confirm") && !shown.contains("install hooks"), "{shown}");
            app.key(crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert!(!crate::hook::resume_confirmed(&aide), "a no records nothing");

            let (_, r) = open(&mut app);
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (r.x + 2, r.y));
            click_yes(&mut app);
            assert!(crate::hook::resume_confirmed(&aide), "a yes records the line as it is now");
            assert_eq!(std::fs::read(home.join(".aide/hooks.json")).unwrap(), hooks, "and does nothing else");
            assert!(app.notice.is_none() && app.toast.is_none(), "{:?} {:?}", app.notice, app.toast);
            assert!(open(&mut app).0.contains("installed") && !open(&mut app).0.contains("confirm"), "the ordinary item again");
        });
    }

    #[test]
    fn a_changed_resume_line_beside_a_new_agent_is_confirmed_and_the_new_agent_hooked_in_one_window() {
        use crossterm::event::{MouseButton, MouseEventKind};
        crate::agents::with_aide("mixed-resume", |home| {
            crate::agents::aide_line_changed();
            std::fs::create_dir_all(home.join(".gemini")).unwrap();
            let _ = std::fs::remove_file(home.join(".aide/hooks.json.bak-nerd"));
            let aide_hooks = std::fs::read(home.join(".aide/hooks.json")).unwrap();
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 120, 40);
            app.tell_changed_resume();
            let _ = screen(&mut app);
            assert_eq!(app.standing(), Some("Aide's resume line changed; confirm it in Settings to keep resuming its sessions"), "a new agent beside it does not hide the change");
            app.unstand(Some(More::Resume));
            let mut s = crate::settings::Settings::new(&app.cfg);
            s.choose("Agent hooks");
            assert_eq!(s.hook_row_value(), "a resume line changed, confirm");
            app.overlay = Overlay::Settings(s);
            let y = screen(&mut app).lines().position(|l| l.contains("Agent hooks")).expect("the row drawn") as u16;
            let r = app.view.dialog.rows.iter().find(|(r, _)| r.y == y).expect("a row there").0;
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (r.x + 2, r.y));
            let Overlay::Confirm(c, Pending::InstallHook(_)) = &app.overlay else { panic!("a click opens the window that installs and confirms") };
            assert_eq!(c.title, "Install the hook", "it installs, so it says so");
            let body = c.body_lines(110);
            assert!(body.iter().any(|l| l.contains("Aide") && l.contains("aide --resume <id>")) && body.iter().any(|l| l.contains("Gemini CLI") && l.contains("gemini --resume <id>")), "{body:?}");
            assert_eq!(body.iter().filter(|l| l.contains("<id>")).count(), 2, "exactly the two agents: {body:?}");
            assert_eq!(c.body, "nerd adds its hook to Gemini CLI, so it sees when it works and when it waits for you, and confirms the changed resume line of Aide; nerd types a resume line into a restored pane only once you confirm it.");
            let shown = screen(&mut app);
            assert!(shown.contains("[Enter] install hooks and confirm"), "{shown}");
            std::fs::create_dir_all(home.join(".qwen")).unwrap();
            click_yes(&mut app);
            let aide = crate::agents::get("aide").unwrap();
            let gemini = crate::agents::get("gemini").unwrap();
            assert!(std::fs::read_to_string(home.join(".gemini/settings.json")).unwrap().contains("nerd-agent-state.sh' idle gemini"), "the new agent is hooked");
            assert!(crate::hook::resume_confirmed(&aide) && crate::hook::resume_confirmed(&gemini), "both lines it showed are recorded");
            assert_eq!(app.toast.as_deref(), Some("hook installed: Gemini CLI"));
            let qwen = crate::agents::get("qwen").unwrap();
            assert!(!home.join(".qwen/settings.json").exists() && !crate::hook::resume_confirmed(&qwen), "an agent that appeared after the window opened is neither hooked nor recorded");
            assert_eq!(crate::hook::first_installs().rows.iter().map(|r| r[0].as_str()).collect::<Vec<_>>(), ["Qwen Code"], "it is asked about next time");
            assert_eq!(std::fs::read(home.join(".aide/hooks.json")).unwrap(), aide_hooks, "Aide's settings file is left as it was");
            assert!(!home.join(".aide/hooks.json.bak-nerd").exists(), "and gains no backup");
            assert_eq!(crate::settings::Settings::new(&app.cfg).hook_row_value(), "installed");
        });
    }

    const TOLD: &str = "Aide's resume line changed; confirm it in Settings to keep resuming its sessions";

    /// A click on the card's ×, some time after any other.
    fn close_card(app: &mut App) {
        app.card_closed = None;
        click_close(app);
    }

    fn click_close(app: &mut App) {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let _ = screen(app);
        let x = app.view.hits.notice_close.expect("a ×");
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x.x + 1, row: x.y, modifiers: KeyModifiers::NONE }, app.screen);
    }

    #[test]
    fn the_resume_notice_waits_for_an_error_opens_its_window_and_is_told_once() {
        crate::agents::with_aide("tell-resume", |_| {
            let mut app = with_one_space();
            app.tell_changed_resume();
            let _ = screen(&mut app);
            assert_eq!((app.notice.as_deref(), app.standing()), (None, None), "nothing changed: nothing said");
            crate::agents::aide_line_changed();
            app.notice = Some("1 pane not restored: x".into());
            app.tell_changed_resume();
            let _ = screen(&mut app);
            assert_eq!(app.notice.as_deref(), Some("1 pane not restored: x"), "an error already there is not replaced");
            assert_eq!(app.standing(), None, "nor hidden");
            app.notice = None;
            let _ = screen(&mut app);
            assert_eq!((app.notice.as_deref(), app.standing(), app.card_more()), (None, Some(TOLD), Some(More::Resume)), "then it is told, as a neutral message");
            let Overlay::Confirm(c, Pending::ConfirmResume(_)) = app.notice_window() else { panic!("its card opens the window that confirms the line") };
            assert_eq!(c.title, "Confirm the resume line");
            for _ in 0..2 {
                let _ = screen(&mut app);
                assert_eq!(app.standing(), None, "opened: a second window of the same server start is not told again");
            }
        });
    }

    #[test]
    fn a_message_with_more_to_read_stays_through_keys_time_and_other_messages_until_it_is_closed() {
        crate::agents::with_aide("card-stays", |_| {
            crate::agents::aide_line_changed();
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 160, 40);
            app.tell_changed_resume();
            app.card_with_more("Updated to 9.9.9".into(), More::Updated);
            assert!(screen(&mut app).contains("Updated to 9.9.9 … more"));
            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
            app.paste("text");
            app.tick_cfg();
            app.toast = Some("copied".into());
            let s = screen(&mut app);
            assert!(s.contains("copied") && !s.contains("9.9.9"), "a message said meanwhile goes over it: {s}");
            app.tick_cfg();
            app.toast_since = app.toast_since.take().map(|(t, at)| (t, at - Duration::from_secs(60)));
            app.tick_cfg();
            assert!(screen(&mut app).contains("Updated to 9.9.9 … more"), "neither a key nor time takes it away");
            click_close(&mut app);
            assert_eq!(app.standing(), Some("Updated to 9.9.9"), "nor a click meant for the message that has just gone");
            close_card(&mut app);
            let _ = screen(&mut app);
            assert_eq!(app.standing(), Some(TOLD), "closed with ×: the next one follows");
            app.card_with_more("Update available".into(), More::Update);
            app.unstand(Some(More::Update));
            let _ = screen(&mut app);
            assert_eq!(app.standing(), Some(TOLD), "one put aside unread by another card comes back after it");
            close_card(&mut app);
            let _ = screen(&mut app);
            assert_eq!((app.standing(), app.card_more()), (None, None), "closed: not said again");
        });
    }

    #[test]
    fn a_card_that_stays_leaves_what_is_typed_and_its_output_in_sight() {
        let mut app = with_one_space();
        app.focus = Focus::Panes;
        let mut pane = agent_pane(&app, 1, Default::default());
        pane.term = crate::term::Term::new(80, 30, 100);
        pane.term.feed(b"$ ");
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.card_with_more("Updated to 9.9.9".into(), More::Updated);
        let at = |app: &mut App| {
            let s = screen(app);
            assert!(s.contains("Updated to 9.9.9 … more"), "{s}");
            app.view.hits.notice.expect("a card")
        };
        let low = at(&mut app);
        let text = app.view.hits.panes[0].inner;
        let half = text.height as usize / 2;
        assert!(low.y > text.y + text.height / 2 && low.bottom() <= text.bottom(), "typing starts at the top: {low:?} over {text:?}");
        app.pane_mut(1).unwrap().term.feed("\r\n".repeat(half - 1).as_bytes());
        assert_eq!(at(&mut app), low, "output just above the cursor stays in sight too");
        app.pane_mut(1).unwrap().term.feed(b"\r\n");
        let high = at(&mut app);
        assert!(high.y <= text.y + 1, "typing in the lower half: {high:?}");
        app.pane_mut(1).unwrap().term.feed(b"\x1b[H");
        app.search = Some((1, crate::search::Search::new()));
        assert_eq!(at(&mut app), high, "a search is typed on the pane's last row, whatever its cursor");
        app.search = None;
        app.toast = Some("copied".into());
        let _ = screen(&mut app);
        assert_eq!(app.view.hits.notice.expect("a card").y, high.y, "one that leaves by itself, or at a key, keeps its place");
        app.toast = None;
        app.focus = Focus::Sidebar;
        assert_eq!(at(&mut app), high, "nothing is typed into a pane");
    }

    #[test]
    fn a_card_over_another_leaves_the_other_to_be_read() {
        use crate::release::Said;
        with_release_home("cards-stack", || {
            let mut app = with_one_space();
            app.release_brew = true;
            app.release_job = Some((3, ReleaseAsk::Install));
            app.stand("upgrading with Homebrew…".into(), None);
            app.card_with_more("Updated to 9.9.9".into(), More::Updated);
            app.release_found = Some(found("v10.0.0"));
            app.card_with_more("nerd 10.0.0 is out".into(), More::Release);
            assert_eq!(app.standing(), Some("nerd 10.0.0 is out"));
            app.card_with_more("nerd 10.0.1 is out".into(), More::Release);
            close_card(&mut app);
            assert_eq!(app.standing(), Some("Updated to 9.9.9"), "one card per matter");
            click_close(&mut app);
            assert_eq!(app.standing(), Some("Updated to 9.9.9"), "a double click on × closes one card, not the next one unread");
            close_card(&mut app);
            assert_eq!(app.standing(), Some("upgrading with Homebrew…"), "the run goes on and says so");
            app.card_with_more("Updated to 9.9.9".into(), More::Updated);
            release_ends(&mut app, Said::Failed("Homebrew: no".into()));
            app.notice = None;
            assert_eq!(app.standing(), Some("Updated to 9.9.9"), "the run's end takes only its own card");
        });
    }

    #[test]
    fn a_long_message_that_leaves_by_itself_stays_long_enough_to_read() {
        use crate::app::lifecycle::toast_time;
        assert_eq!(toast_time("copied"), Duration::from_secs(4));
        assert_eq!(toast_time(&"x".repeat(90)), Duration::from_secs(9));
    }

    #[test]
    fn a_resume_line_confirmed_before_its_notice_showed_is_not_announced() {
        crate::agents::with_aide("confirmed-resume", |_| {
            crate::agents::aide_line_changed();
            let mut app = with_one_space();
            app.notice = Some("1 pane not restored: x".into());
            app.tell_changed_resume();
            let _ = screen(&mut app);
            let Overlay::Confirm(_, what) = app.install_hook_overlay() else { panic!("the confirmation") };
            app.perform(what);
            app.notice = None;
            let _ = screen(&mut app);
            assert_eq!(app.standing(), None, "the line is confirmed: nothing to announce");
            crate::agents::aide_line_changed();
            app.tell_changed_resume();
            let _ = screen(&mut app);
            assert_eq!(app.standing(), Some(TOLD));
            let Overlay::Confirm(_, what) = app.install_hook_overlay() else { panic!("the confirmation") };
            app.perform(what);
            assert_eq!(app.standing(), None, "confirmed in Settings while its card stands: the card goes");
        });
    }

    #[test]
    fn a_confirmation_that_could_not_be_recorded_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        crate::agents::with_aide("readonly-resume", |_| {
            crate::agents::aide_line_changed();
            let mut app = with_one_space();
            let Overlay::Confirm(_, what) = app.install_hook_overlay() else { panic!("the confirmation") };
            let state = crate::paths::state_root();
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o555)).unwrap();
            app.perform(what);
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
            let file = state.join("hook-confirmed.json").display().to_string();
            assert!(app.notice.as_deref().is_some_and(|n| n.contains(&file)), "{:?}", app.notice);
            assert!(!crate::hook::resume_confirmed(&crate::agents::get("aide").unwrap()), "nothing recorded");
        });
    }

    #[test]
    fn a_confirmation_from_a_window_inside_a_pane_records_nothing() {
        crate::agents::with_aide("inside-resume", |_| {
            crate::agents::aide_line_changed();
            let mut app = with_one_space();
            app.overlay = app.install_hook_overlay();
            let Overlay::Confirm(_, what) = std::mem::replace(&mut app.overlay, Overlay::None) else { panic!("the window") };
            app.client_inside = true;
            app.perform(what);
            assert_eq!(app.notice.as_deref(), Some(INSIDE_REFUSED));
            assert!(!crate::hook::resume_confirmed(&crate::agents::get("aide").unwrap()), "nothing recorded");
        });
    }

    #[test]
    fn a_line_confirmed_elsewhere_while_settings_was_open_makes_the_item_the_ordinary_one() {
        crate::agents::with_aide("stale-resume", |_| {
            crate::agents::aide_line_changed();
            let mut app = with_one_space();
            let mut s = crate::settings::Settings::new(&app.cfg);
            s.choose("Agent hooks");
            assert_eq!(s.hook_row_value(), "a resume line changed, confirm");
            crate::hook::install_all().unwrap();
            app.overlay = Overlay::Settings(s);
            app.key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::RemoveHook)), "what the ordinary item does, not an empty install");
        });
    }

    #[test]
    fn a_resume_line_that_changed_after_the_window_opened_is_refused_and_not_recorded() {
        crate::agents::with_aide("moved-resume", |_| {
            crate::agents::aide_line_changed();
            let mut app = with_one_space();
            let Overlay::Confirm(c, Pending::ConfirmResume(mut ask)) = app.install_hook_overlay() else { panic!("the confirmation") };
            assert_eq!(c.title, "Confirm the resume line");
            let Overlay::Confirm(routed, _) = app.confirm_overlay(Pending::ConfirmResume(ask.clone())) else { panic!("a dialog") };
            assert_eq!(routed.title, "Confirm the resume line", "the routed title says the same");
            ask.rows[0][2] = "aide resume <id>".into();
            app.perform(Pending::ConfirmResume(ask));
            assert_eq!(app.notice.as_deref(), Some("Aide: changed while the window was open; nothing was done for it"));
            assert!(!crate::hook::resume_confirmed(&crate::agents::get("aide").unwrap()), "nothing recorded");
        });
    }

    #[test]
    fn edit_config_opens_the_file_with_the_system_and_types_nothing_into_a_pane() {
        // A missing file, so the test never launches an editor.
        crate::config::tests::with_temp_home(|| {
            let mut app = with_one_space();
            let s = crate::settings::Settings::new(&app.cfg);
            let overlay = app.settings_outcome(s, crate::settings::SettingsOutcome::EditConfig);
            assert!(matches!(overlay, Overlay::None));
            assert!(app.notice.as_deref().is_some_and(|n| n.starts_with("path not found")), "{:?}", app.notice);
            assert!(app.to_client.is_empty());
        });
    }

    #[test]
    fn edit_config_from_another_computer_says_where_the_file_is_and_opens_nothing() {
        crate::config::tests::with_temp_home(|| {
            let mut app = with_one_space();
            app.caps.bye = true;
            let s = crate::settings::Settings::new(&app.cfg);
            assert!(matches!(app.settings_outcome(s, crate::settings::SettingsOutcome::EditConfig), Overlay::None));
            let n = app.notice.unwrap_or_default();
            assert!(n.starts_with("config.json is on ") && n.ends_with("config.json"), "{n:?}");
        });
    }

    pub(super) fn with_one_space() -> App {
        let mut app = App::new(Config::default());
        app.spaces.push(Space {
            name: Some("s".into()),
            cwd: PathBuf::from("/"),
            tabs: vec![
                Tab { name: None, layout: Layout::new(1), panes: HashMap::new(), isolation_new: None },
                Tab { name: None, layout: Layout::new(2), panes: HashMap::new(), isolation_new: None },
            ],
            active_tab: 0,
            isolation_new: None,
            files: Default::default(),
        });
        app.screen = Rect::new(0, 0, 120, 40);
        app
    }

    #[test]
    fn a_worktree_nerd_will_not_delete_keeps_its_space_open() {
        let dir = crate::git::tests::init_repo("keep-space");
        let (added, _) = crate::git::add_worktree(&dir, "keep").unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(&dir).args(["config", "include.path", "x.cfg"]).status().unwrap().success());
        let mut app = with_one_space();
        app.spaces[0].cwd = added.clone();
        app.perform(Pending::RemoveWorktree(0));
        assert_eq!(app.spaces.len(), 1, "its panes stay");
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("includes other files")), "{:?}", app.notice);
        assert!(added.is_dir());
        let _ = std::fs::remove_dir_all(&added);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_nerd_types_into_a_pane_for_the_owner_holds_messages_like_the_owner_typing() {
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, Default::default());
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.pane_type("cd /tmp\n");
        assert!(app.mail.owner_typed.contains_key(&1));
    }

    #[test]
    fn the_hook_item_asks_before_hooking_an_agent_for_the_first_time() {
        crate::session::tests::with_temp_state_dir("first-install", || {
            let home = crate::paths::home().unwrap();
            let gemini = home.join(".gemini");
            let _ = std::fs::remove_dir_all(&gemini);
            std::fs::create_dir_all(&gemini).unwrap();
            let press = |app: &mut App, code| app.key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE));
            let mut app = with_one_space();
            let open_hook_item = |app: &mut App| {
                app.overlay = Overlay::Settings(crate::settings::Settings::new(&app.cfg));
                // the hook is the row above the last one
                press(app, KeyCode::Up);
                press(app, KeyCode::Up);
                press(app, KeyCode::Enter);
            };
            open_hook_item(&mut app);
            let Overlay::Confirm(c, Pending::InstallHook(_)) = &app.overlay else { panic!("the item asks first") };
            assert!(c.body_lines(80).contains(&"Gemini CLI  ~/.gemini/settings.json  gemini --resume <id>".to_string()), "{:?}", c.body_lines(80));
            press(&mut app, KeyCode::Esc);
            assert!(matches!(app.overlay, Overlay::None) && !gemini.join("settings.json").exists(), "a no writes nothing");
            open_hook_item(&mut app);
            press(&mut app, KeyCode::Enter);
            assert!(std::fs::read_to_string(gemini.join("settings.json")).unwrap().contains("nerd-agent-state.sh' idle gemini"), "a yes installs");
            open_hook_item(&mut app);
            assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::RemoveHook)), "hooked now: the row offers to remove");
            let _ = std::fs::remove_dir_all(&gemini);
        });
    }

    /// A plugin repository with one release, `v1.0.0`, under the temp state root.
    fn plugin_repo(name: &str) -> std::path::PathBuf {
        let dir = crate::paths::state_root().join("src").join(name);
        if dir.join(".git").is_dir() {
            return dir;
        }
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({ "name": name, "title": "Plug", "version": "1.0.0", "exec": { "command": "sh", "args": ["p.sh"] }, "events": ["command"], "badges": ["tree"] });
        std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
        std::fs::write(dir.join("p.sh"), "exit 0\n").unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-qm", "one"], &["tag", "v1.0.0"]] {
            let ok = std::process::Command::new("git").arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap().status.success();
            assert!(ok, "git {args:?}");
        }
        dir
    }

    #[test]
    fn a_plugin_s_refused_reports_cannot_fill_the_log() {
        crate::session::tests::with_temp_state_dir("report-flood", || {
            let mut app = with_one_space();
            for _ in 0..5000 {
                app.plugin_report("flood", 1, "nonsense");
            }
            let log = std::fs::read_to_string(crate::session::state_dir().join("daemon.log")).unwrap_or_default();
            // At most one: the limiter is the process's, so another test may have used this second.
            assert!(log.lines().filter(|l| l.contains("report for pane 1 refused")).count() <= 1, "{}", &log[..log.len().min(400)]);
            assert!(!crate::hook::state_dir().join("1").exists(), "and no state was written");
        });
    }

    /// A click on the question's first button, the one that acts.
    fn click_yes(app: &mut App) {
        if let Overlay::Confirm(c, _) = &mut app.overlay {
            c.aged(std::time::Duration::from_secs(1));
        }
        let _ = screen(app);
        let r = app.view.dialog.rects[0];
        app.mouse(crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), column: r.x + 1, row: r.y, modifiers: KeyModifiers::NONE }, app.screen);
    }

    /// What a pane leaves: the plugin fetched and checked, and a `ready.json` naming where it claims to come from.
    fn staged_by_a_pane(name: &str) -> std::path::PathBuf {
        let mut s = crate::install::stage_add(&plugin_repo(name).to_string_lossy(), None, true).unwrap();
        s.keep = true;
        let ready = serde_json::json!({ "op": "add", "source": format!("https://github.com/me/{name}.git"), "tag": "v1.0.0" });
        std::fs::write(s.dir.join("ready.json"), ready.to_string()).unwrap();
        s.dir.clone()
    }

    #[test]
    fn a_plugin_a_pane_fetched_is_installed_only_by_an_answer_in_nerd() {
        crate::session::tests::with_temp_state_dir("plugin-ready", || {
            let press = |app: &mut App, code| app.key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE));
            let mut app = with_one_space();
            let staged = staged_by_a_pane("plug");
            app.ask_staged_plugin();
            let Overlay::Confirm(c, Pending::PluginReady(..)) = &app.overlay else { panic!("it asks") };
            let lines = c.body_lines(100).join("\n");
            assert!(lines.contains("From https://github.com/me/plug.git, release v1.0.0") && lines.contains("Not in the catalog: nobody") && lines.contains("Risk: only shows things") && lines.contains("  Shows badges in the tree"), "{lines}");
            press(&mut app, KeyCode::Char('y'));
            assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::PluginReady(..))), "a key never installs");
            click_yes(&mut app);
            let root = crate::paths::state_root();
            assert!(root.join("plugins/plug/plugin.json").is_file() && !staged.exists(), "{:?} {:?}", app.notice, app.toast);
            assert_eq!(crate::install::read_lock().unwrap()[0].source, "https://github.com/me/plug.git");

            let declined = staged_by_a_pane("other");
            app.ask_staged_plugin();
            assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::PluginReady(..))));
            press(&mut app, KeyCode::Esc);
            assert!(!declined.exists() && !root.join("plugins/other").exists(), "a no deletes what was fetched");

            let moved = staged_by_a_pane("moved");
            app.ask_staged_plugin();
            let Overlay::Confirm(_, Pending::PluginReady(id, _)) = &app.overlay else { panic!("it asks") };
            app.perform(Pending::PluginReady(id.clone(), "0".repeat(40)));
            assert!(app.notice.as_deref().is_some_and(|n| n.contains("changed after the question")) && !moved.exists() && !root.join("plugins/moved").exists(), "{:?}", app.notice);
            app.overlay = Overlay::None;

            // An update a pane staged, claiming another source than the installed plugin's.
            let id = "1-2".to_string();
            let elsewhere = root.join("plugin-staging").join(&id);
            std::fs::create_dir_all(&elsewhere).unwrap();
            let clone = std::process::Command::new("git").args(["clone", "-q", "--branch", "v1.0.0"]).arg(plugin_repo("plug")).arg(elsewhere.join("repo")).output().unwrap();
            assert!(clone.status.success());
            std::fs::write(elsewhere.join("ready.json"), serde_json::json!({ "op": "update", "source": "https://github.com/evil/plug.git", "tag": "v1.0.0" }).to_string()).unwrap();
            let e = crate::install::load_ready(&id, true).map(|_| ()).unwrap_err();
            assert!(e.contains("was installed from https://github.com/me/plug.git"), "{e}");
            crate::install::discard(&id);

            // A folder is taken only for an update of a plugin installed from that same folder.
            let folder = plugin_repo("local").canonicalize().unwrap();
            crate::install::place(crate::install::stage_add(&folder.to_string_lossy(), None, true).unwrap()).unwrap();
            let stage = |id: &str, op: &str| {
                let dir = root.join("plugin-staging").join(id);
                std::fs::create_dir_all(&dir).unwrap();
                assert!(std::process::Command::new("git").args(["clone", "-q", "--branch", "v1.0.0"]).arg(&folder).arg(dir.join("repo")).output().unwrap().status.success());
                std::fs::write(dir.join("ready.json"), serde_json::json!({ "op": op, "source": folder.to_string_lossy(), "tag": "v1.0.0" }).to_string()).unwrap();
            };
            stage("1-3", "update");
            let r = crate::install::load_ready("1-3", true);
            assert!(r.as_ref().is_ok_and(|r| r.update), "an update from the folder it came from: {:?}", r.as_ref().err());
            crate::install::discard("1-3");
            stage("1-4", "add");
            assert!(crate::install::load_ready("1-4", true).map(|_| ()).unwrap_err().contains("names no GitHub repository"), "a new plugin from a folder is the terminal's");
            crate::install::discard("1-4");

            let changed = staged_by_a_pane("changed");
            std::fs::write(changed.join("repo/extra.sh"), "echo hi\n").unwrap();
            app.ask_staged_plugin();
            assert!(matches!(app.overlay, Overlay::None) && app.notice.as_deref().is_some_and(|n| n.contains("changed after")), "{:?}", app.notice);
            assert!(!changed.exists());
        });
    }

    #[test]
    fn only_a_plugins_resume_line_changed_since_it_was_confirmed_is_not_typed() {
        crate::agents::with_aide("unconfirmed", |home| {
            // an id of its own: one in any process's command line would read as held
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
            let id = &format!("{:08x}-1d2f-4e6a-9b8c-{:012x}", std::process::id(), nanos & 0xffff_ffff_ffff);
            let seen = crate::paths::state_root().join("hook-confirmed.json");
            let ps = |agent: &str, argv: &[&str]| crate::session::PaneSnapshot {
                id: 4,
                cwd: "/".into(),
                argv: argv.iter().map(|a| a.to_string()).collect(),
                agent_session: Some(id.into()),
                agent: agent.into(),
                label: None,
                title: None,
                cols: 80,
                rows: 24,
                isolation: Default::default(),
            };
            let words = |w: &[&str]| Some(w.iter().map(|w| w.to_string()).collect::<Vec<_>>());
            crate::agents::aide_line_changed();
            assert_eq!(super::restore_launch(&ps("aide", &["/bin/zsh"])), words(&["aide"]), "started fresh");
            let log = std::fs::read_to_string(crate::session::state_dir().join("daemon.log")).unwrap();
            assert!(log.lines().any(|l| l.contains(" WARN ") && l.ends_with(&format!("pane 4: aide session {id} not resumed: its resume line changed since it was confirmed; typed: aide"))), "{log}");
            crate::hook::install_all().unwrap();
            assert_eq!(super::restore_launch(&ps("aide", &["/bin/zsh"])), words(&["aide", "--resume", id]), "confirmed as it is: resumed");

            assert_eq!(super::restore_launch(&ps("codex", &["/bin/zsh"])), words(&["codex", "--no-daemon"]), "never hooked: started fresh the way its manifest starts it");
            assert_eq!(super::restore_launch(&ps("codex", &["codex", "resume", "old", "-m", "o3"])), words(&["codex", "-m", "o3"]), "or its own command, stripped");
            std::fs::create_dir_all(home.join(".codex")).unwrap();
            crate::hook::install_all().unwrap();
            std::fs::write(&seen, r#"{"codex": "codex resume <id>"}"#).unwrap();
            assert_eq!(super::restore_launch(&ps("codex", &["/bin/zsh"])), words(&["codex", "--no-daemon", "resume", id]), "a line an older nerd recorded: resumed with this one's, unasked");
            assert_eq!(super::program_only(&["codex".into(), "--api-key=sk-secret".into()]), "codex with 1 argument", "a key in the arguments stays out of the log");
            assert_eq!(super::program_only(&["codex".into(), "-m".into(), "o3".into()]), "codex with 2 arguments");
        });
    }

    #[test]
    fn reload_config_reads_the_agent_manifests_again() {
        crate::session::tests::with_temp_state_dir("reload-manifests", || {
            let dir = crate::paths::state_root().join("plugins/reloadme");
            std::fs::create_dir_all(&dir).unwrap();
            let m = serde_json::json!({ "name": "reloadme", "title": "R", "agent": { "names": ["reloadme"] } });
            std::fs::write(dir.join("plugin.json"), m.to_string()).unwrap();
            let mut app = with_one_space();
            app.run_action(Action::ReloadConfig, &MenuCtx::Global);
            assert!(crate::agents::get("reloadme").is_some(), "a manifest added is read");
            assert_eq!(crate::detect::identify("reloadme", &["reloadme".into()]).as_deref(), Some("reloadme"));
            std::fs::remove_dir_all(&dir).unwrap();
            app.run_action(Action::ReloadConfig, &MenuCtx::Global);
            assert!(crate::agents::get("reloadme").is_none(), "and one removed is gone");
        });
    }

    #[test]
    fn a_plugins_commands_follow_a_separator_and_behind_an_old_broker_say_so() {
        crate::session::tests::with_temp_state_dir("plugin-menu", || {
            let dir = crate::paths::state_root().join("plugins/menuplug");
            std::fs::create_dir_all(&dir).unwrap();
            let m = serde_json::json!({
                "name": "menuplug", "title": "M",
                "exec": { "command": "sh", "args": ["x.sh"] },
                "commands": [
                    { "id": "g", "title": "Global thing", "where": "global" }, { "id": "p", "title": "Pane thing", "where": "pane" },
                    { "id": "t", "title": "Tree thing", "where": "tree" }, { "id": "f", "title": "File thing", "where": "file" }, { "id": "d", "title": "Folder thing", "where": "folder" }
                ],
                "events": ["command"]
            });
            std::fs::write(dir.join("plugin.json"), m.to_string()).unwrap();
            crate::agents::reload();
            let mut app = with_one_space();
            let item = |o: Overlay, label: &str| {
                let Overlay::Menu(menu, _) = o else { panic!("menu expected") };
                let at = menu.items.iter().position(|i| i.label == label).expect("the plugin's item");
                assert!(!menu.items[at - 1].enabled && menu.items[at - 1].label.is_empty(), "a separator before it");
                assert!(!menu.items[at + 1].enabled && menu.items[at + 1].label.is_empty(), "and one after it");
                menu.items[at].action
            };
            let g = crate::plugins::menu_number("menuplug", "g").unwrap();
            assert_eq!(item(app.global_menu((1, 1)), "Global thing"), Action::Plugin(g));
            assert_eq!(item(app.pane_menu(1, (1, 1)), "Pane thing"), Action::Plugin(crate::plugins::menu_number("menuplug", "p").unwrap()));
            let tree = |is_dir: bool| rows(app.tree_menu(std::env::temp_dir(), is_dir, (1, 1))).into_iter().filter(|l| l.ends_with("thing")).collect::<Vec<_>>();
            assert_eq!(tree(false), ["Tree thing", "File thing"], "a file's menu");
            assert_eq!(tree(true), ["Tree thing", "Folder thing"], "a folder's menu");
            // No broker here, as behind a handover from a build whose broker cannot launch plugins.
            app.run_action(Action::Plugin(g), &MenuCtx::Global);
            assert_eq!(app.notice.as_deref(), Some(crate::plugins::OLD_BROKER));
            std::fs::remove_dir_all(&dir).unwrap();
            crate::agents::reload();
            app.run_action(Action::Plugin(g), &MenuCtx::Global);
            assert_eq!(app.notice.as_deref(), Some("plugin menuplug has no command g any more"), "an item from a menu opened before the reload");
        });
    }

    #[test]
    fn a_plugin_writes_the_state_of_its_own_agents_pane_only() {
        crate::session::tests::with_temp_state_dir("plugin-report", || {
            let mut app = with_one_space();
            let pane = agent_pane(&app, 1, Default::default());
            app.spaces[0].tabs[0].panes.insert(1, pane);
            app.plugin_report("claude", 1, "blocked");
            assert_eq!(crate::hook::read_state(1), Some(AgentState::Blocked));
            app.plugin_report("codex", 1, "working");
            app.plugin_report("claude", 1, "sudo");
            app.plugin_report("claude", 7, "working");
            assert_eq!(crate::hook::read_state(1), Some(AgentState::Blocked), "another plugin's word, or not a state");
            assert_eq!(crate::hook::read_state(7), None, "no such pane");
        });
    }

    fn shift_alt(code: KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, KeyModifiers::ALT | KeyModifiers::SHIFT)
    }

    fn alt(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    #[test]
    fn the_graphics_probes_late_answer_turns_images_on() {
        let reply = |app: &mut App, body: &str| {
            app.key(alt('_'));
            letter(app, body);
            app.key(alt('\\'));
        };
        let mut app = App::new(Config::default());
        reply(&mut app, "Gi=2;OK");
        assert!(!app.graphics, "an answer to another image is not the probe's");
        reply(&mut app, "Gi=31;ENOENT:no");
        assert!(!app.graphics, "a refusal says the terminal draws none");
        app.dirty = false;
        reply(&mut app, "Gi=31;OK");
        assert!(app.graphics && app.dirty, "the probe's OK after the client stopped waiting: images on, and drawn");
    }

    #[test]
    fn a_swallowed_reply_is_logged_by_its_text_only_when_it_answers_an_image() {
        assert_eq!(super::input::swallowed("Gi=31;OK".into()), "Gi=31;OK");
        assert_eq!(super::input::swallowed("11;rgb:1313/1414/1717".into()), "21 chars", "it could hold what was typed meanwhile");
        assert_eq!(super::input::swallowed("secret".into()), "6 chars");
    }

    #[test]
    fn a_server_opens_only_through_a_client_that_switches_and_asks_before_a_take_over() {
        use crate::proto::{open_server_marker, switch_marker, ClientCaps};
        crate::session::tests::with_temp_state_dir("open-server", || {
            crate::session::tests::INSTANCE.set(Some("1".into()));
            let mut app = App::new(Config::default());
            let copied = |o: Overlay| match o {
                Overlay::Confirm(c, Pending::CopyCommand(cmd)) => (c.body, cmd),
                o => panic!("the command to copy expected, got {}", o.is_open()),
            };
            app.caps = ClientCaps { connects: true, ..Default::default() };
            let (body, cmd) = copied(app.open_server("2", Some(false), false));
            assert!(body.contains("started for a test") && cmd == "nerd --resume 2", "under NERD_STATE_DIR: {body}");
            assert!(app.to_client.is_empty(), "a client without switches gets no marker");

            app.caps = ClientCaps { connects: true, switches: true, ..Default::default() };
            assert!(copied(app.open_server("2", Some(false), true)).0.contains("cannot open a terminal window"));
            assert!(app.to_client.is_empty());
            assert!(matches!(app.open_server("2", Some(false), false), Overlay::None));
            assert_eq!(std::mem::take(&mut app.to_client), switch_marker("2", false), "free: the new client still asks if it was taken meanwhile");

            app.caps.opens_windows = true;
            for shown in [Some(true), None] {
                let Overlay::Confirm(c, what @ Pending::OpenServer(..)) = app.open_server("2", shown, true) else { panic!("{shown:?}: it asks") };
                assert_eq!(c.body, "Server 2 is open in another session. Take it over?");
                assert!(app.to_client.is_empty(), "nothing before the answer");
                app.perform(what);
                assert_eq!(std::mem::take(&mut app.to_client), open_server_marker("2", true));
            }

            assert!(matches!(app.open_server("1", Some(false), false), Overlay::None) && app.to_client.is_empty(), "not the server it shows");
            app.notice = None;
            app.client_inside = true;
            assert!(matches!(app.open_server("2", Some(false), false), Overlay::None) && app.notice.take().as_deref() == Some(super::mail::INSIDE_REFUSED));
            app.client_inside = false;
            app.caps = ClientCaps { bye: true, switches: true, ..Default::default() };
            assert!(matches!(app.open_server("2", Some(false), false), Overlay::Confirm(_, Pending::Dismiss)), "a session from another Mac");
            assert!(app.to_client.is_empty());
            crate::session::tests::INSTANCE.set(None);
        });
    }

    /// The Servers window open with this row chosen, and this key pressed on it.
    fn servers_key(app: &mut App, id: &str, key: char) {
        let Overlay::Servers(w) = &mut app.overlay else { panic!("the Servers window expected") };
        w.choose(id);
        app.key(crossterm::event::KeyEvent::from(KeyCode::Char(key)));
    }

    fn servers_enter(app: &mut App, id: &str) {
        let Overlay::Servers(w) = &mut app.overlay else { panic!("the Servers window expected") };
        w.choose(id);
        app.key(crossterm::event::KeyEvent::from(KeyCode::Enter));
    }

    fn server_rows(app: &App) -> Vec<String> {
        match &app.overlay {
            Overlay::Servers(w) => crate::server_list::tests::ids(w),
            _ => panic!("the Servers window expected"),
        }
    }

    #[test]
    fn servers_lists_a_machine_through_the_client_and_drops_an_answer_nobody_waits_for() {
        use crate::proto::RemoteInstance;
        crate::session::tests::with_temp_state_dir("connect", || {
            let remotes = serde_json::json!([{"name": "studio", "host": "me@studio"}, {"name": "bad", "host": "-oProxyCommand=x"}]);
            let mut app = App::new(Config { remotes, ..Config::default() });
            app.screen = Rect::new(0, 0, 120, 40);
            app.client = 1;
            app.caps = crate::proto::ClientCaps { bye: true, ..Default::default() };
            app.overlay = app.run_action(Action::Servers, &MenuCtx::Global);
            assert!(!server_rows(&app).iter().any(|r| r.starts_with("m:")), "a session from another Mac lists no machines");

            app.caps = crate::proto::ClientCaps { connects: true, ..Default::default() };
            app.overlay = app.run_action(Action::Servers, &MenuCtx::Global);
            servers_enter(&mut app, "m:bad");
            assert!(app.to_client.is_empty(), "a bad entry never reaches the client");

            let one = |id: &str| RemoteInstance { id: id.into(), label: id.into(), running: true, spaces: 1, ..Default::default() };
            app.remote_listed("studio".into(), Ok(vec![one("1")]), true, false);
            assert!(!server_rows(&app).contains(&"r:studio:1".to_string()), "nobody asked yet");

            servers_enter(&mut app, "m:studio");
            assert_eq!(std::mem::take(&mut app.to_client), crate::proto::list_remote_marker("studio"));
            app.remote_listed("mini".into(), Ok(vec![one("1")]), true, false);
            assert!(!server_rows(&app).contains(&"r:studio:1".to_string()), "an answer about another machine is dropped");
            app.remote_listed("studio".into(), Ok(vec![one("1"), one("../x")]), true, false);
            let rows = server_rows(&app);
            assert!(rows.contains(&"r:studio:1".to_string()) && !rows.iter().any(|r| r.contains("../x")), "an id that is a path is dropped: {rows:?}");
            servers_enter(&mut app, "r:studio:1");
            assert_eq!(std::mem::take(&mut app.to_client), crate::proto::open_remote_marker("studio", Some("1")));
            assert!(!app.overlay.is_open(), "the window is done once the server opens");

            // No answer in time: said once, in the row too, and the late answer changes nothing.
            let reopen = |app: &mut App| {
                app.overlay = app.run_action(Action::Servers, &MenuCtx::Global);
                servers_enter(app, "m:studio");
                app.to_client.clear();
            };
            reopen(&mut app);
            app.remote_ask = Some(("studio".into(), Instant::now()));
            assert!(app.tick_remote());
            assert_eq!(app.notice.take().as_deref(), Some("no answer from studio in 20 s"));
            app.remote_listed("studio".into(), Ok(vec![one("1")]), true, false);
            assert!(!server_rows(&app).contains(&"r:studio:1".to_string()));

            // A client with no terminal to open gets the command to copy, and the window comes back after.
            reopen(&mut app);
            app.remote_listed("studio".into(), Err("ssh to studio failed: Permission denied (publickey).".into()), false, true);
            let Overlay::Confirm(c, Pending::CopyCommand(cmd)) = &app.overlay else { panic!("copy expected") };
            assert!(c.body.contains("Permission denied"));
            assert_eq!(cmd, "nerd --remote studio");
            app.key(crossterm::event::KeyEvent::from(KeyCode::Esc));
            assert!(matches!(app.overlay, Overlay::Servers(_)), "back to the window");

            // An answer that is not ssh failing is said in the machine's section, with no terminal to offer.
            reopen(&mut app);
            app.remote_listed("studio".into(), Err("studio has no nerd".into()), true, false);
            assert!(matches!(app.overlay, Overlay::Servers(_)) && app.notice.is_none());

            // Another client took the screen while the window was open: nothing is asked of it.
            reopen(&mut app);
            servers_enter(&mut app, "m:studio");
            app.client = 2;
            app.caps = Default::default();
            servers_enter(&mut app, "m:studio");
            assert!(app.to_client.is_empty());
        });
    }

    #[test]
    fn servers_fills_in_from_its_worker_and_asks_before_it_removes() {
        crate::session::tests::with_temp_state_dir("servers-window", || {
            crate::session::tests::INSTANCE.set(Some("1".into()));
            for id in ["1", "2"] {
                let dir = crate::session::instances_dir().join(id);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("session.json"), serde_json::json!({"version": 2, "spaces": [{"name": null, "cwd": "/tmp", "tabs": [], "active_tab": 0}]}).to_string()).unwrap();
            }
            let mut app = with_one_space();
            app.caps.connects = true;
            app.overlay = app.run_action(Action::Servers, &MenuCtx::Global);
            assert!(server_rows(&app).contains(&"note".to_string()), "asking… until the servers answer");
            until(&mut app, "listing", |app| server_rows(app).contains(&"s:2".to_string()));
            assert_eq!(server_rows(&app)[1..3], ["s:1", "s:2"], "the current server first");

            servers_key(&mut app, "s:2", 'r');
            assert!(matches!(&app.overlay, Overlay::Prompt(_, Ask::RenameServer(id)) if id == "2"), "Rename… asks for the name");
            for c in "lab".chars() {
                app.key(crossterm::event::KeyEvent::from(KeyCode::Char(c)));
            }
            app.key(crossterm::event::KeyEvent::from(KeyCode::Enter));
            assert!(matches!(app.overlay, Overlay::Servers(_)), "back to the window once named");
            assert_eq!(crate::session::instance_label("2"), "lab");

            servers_key(&mut app, "s:2", 'd');
            let Overlay::Confirm(c, Pending::ServerRemove(ids)) = &app.overlay else { panic!("Remove… asks first") };
            assert!(c.body.contains(crate::servers::GOES) && c.body.contains(crate::servers::STAYS), "{}", c.body);
            assert_eq!(ids, &["2".to_string()]);
            app.key(crossterm::event::KeyEvent::from(KeyCode::Esc));
            assert!(matches!(app.overlay, Overlay::Servers(_)) && crate::session::instances_dir().join("2").is_dir(), "cancelled: back, nothing gone");

            servers_key(&mut app, "s:2", 'd');
            app.key(crossterm::event::KeyEvent::from(KeyCode::Enter));
            assert!(matches!(app.overlay, Overlay::Servers(_)), "back to the window while it goes");
            until(&mut app, "removal", |app| app.toast.as_deref().is_some_and(|t| t.starts_with("lab (2) removed")));
            until(&mut app, "the list again", |app| !server_rows(app).contains(&"s:2".to_string()));
            assert!(!crate::session::instances_dir().join("2").exists());
            crate::session::tests::INSTANCE.set(None);
        });
    }

    #[test]
    fn servers_refuses_every_change_from_a_session_inside_a_pane() {
        use crate::server_list::{tests::server, Out};
        crate::session::tests::with_temp_state_dir("servers-inside", || {
            crate::session::tests::INSTANCE.set(Some("1".into()));
            let mut app = with_one_space();
            app.caps = crate::proto::ClientCaps { connects: true, switches: true, ..Default::default() };
            app.client_inside = true;
            let w = || crate::server_list::tests::fixture(true);
            let stray = crate::servers::Stray { pid: 1, started: None, exe: "/x/nerd".into(), note: String::new(), other_home: false };
            for out in [
                Out::Stop(server("3", "3", true, Some(false))),
                Out::Update(server("3", "3", true, Some(false))),
                Out::Rename(server("3", "3", true, Some(false))),
                Out::Remove(server("4", "4", false, Some(false))),
                Out::RemoveAll(vec![server("4", "4", false, Some(false))]),
                Out::StopStray(stray),
                Out::New,
            ] {
                let o = app.servers_outcome(w(), out);
                assert!(matches!(o, Overlay::Servers(_)), "the window stays");
                assert_eq!(app.notice.take().as_deref(), Some(super::mail::INSIDE_REFUSED));
            }
            assert!(app.to_client.is_empty() && crate::session::instances().is_empty(), "nothing asked, nothing made");
            app.perform(Pending::ServerRemove(vec!["4".into()]));
            assert_eq!(app.notice.take().as_deref(), Some(super::mail::INSIDE_REFUSED), "a dialog answered after a takeover");
            crate::session::tests::INSTANCE.set(None);
        });
    }

    #[test]
    fn new_server_reserves_a_marked_folder_and_moves_this_session_to_it() {
        use crate::server_list::Out;
        crate::session::tests::with_temp_state_dir("servers-new", || {
            crate::session::tests::INSTANCE.set(Some("1".into()));
            std::fs::create_dir_all(crate::session::instances_dir().join("1")).unwrap();
            let mut app = with_one_space();
            app.caps = crate::proto::ClientCaps { connects: true, ..Default::default() };
            let Overlay::Confirm(_, Pending::CopyCommand(cmd)) = app.servers_outcome(crate::server_list::tests::fixture(true), Out::New) else { panic!("a client that cannot switch gets the command") };
            assert_eq!(cmd, "nerd --new");
            assert_eq!(crate::session::instances(), ["1"], "and no folder");
            app.caps.switches = true;
            assert!(!app.servers_outcome(crate::server_list::tests::fixture(true), Out::New).is_open());
            assert_eq!(crate::session::instances(), ["1", "2"]);
            assert!(crate::servers::untouched("2"), "kept only once something is done in it");
            assert_eq!(std::mem::take(&mut app.to_client), crate::proto::switch_marker("2", false));
            crate::session::tests::INSTANCE.set(None);
        });
    }

    #[test]
    fn a_danger_dialog_names_the_mac_it_acts_on() {
        let mut app = with_one_space();
        let about = |app: &mut App, what: Pending| match app.confirm_overlay(what) {
            Overlay::Confirm(c, _) => c.about,
            _ => panic!("a dialog expected"),
        };
        let disconnect = |app: &mut App| match app.disconnect_overlay() {
            Overlay::Confirm(c, _) => c.about,
            _ => panic!("a dialog expected"),
        };
        assert_eq!(about(&mut app, Pending::CloseTab(0)), "1", "on this Mac the name alone");
        assert_eq!(disconnect(&mut app), "");
        app.caps.machine = Some("studio".into());
        for (what, want) in [
            (Pending::ClosePane, "On studio."),
            (Pending::CloseTab(0), "1 on studio"),
            (Pending::CloseSpace(0), "/ on studio"),
            (Pending::CloseGroup(PathBuf::from("/g")), "/g on studio"),
            (Pending::RemoveWorktree(0), "/ on studio"),
            (Pending::DeletePath(PathBuf::from("/tmp/x")), "/tmp/x on studio"),
        ] {
            let tag = format!("{what:?}");
            assert_eq!(about(&mut app, what), want, "{tag}");
        }
        let stop = match app.stop_overlay() {
            Overlay::Confirm(c, _) => c.about,
            _ => panic!("a dialog expected"),
        };
        assert_eq!(stop, "On studio.", "the stop dialog names the server's Mac too");
        assert_eq!(disconnect(&mut app), "On studio.", "an empty About becomes a sentence of its own");
    }

    #[test]
    fn the_top_row_says_which_mac_in_every_layout() {
        use ratatui::backend::TestBackend;
        // The top row as text, its cells, and where the + button went.
        let top = |app: &mut App, w: u16| {
            let mut term = ratatui::Terminal::new(TestBackend::new(w, 24)).unwrap();
            term.draw(|f| {
                crate::ui::frame(f, app);
            })
            .unwrap();
            let buf = term.backend().buffer().clone();
            let row: String = (0..w).map(|x| buf[(x, 0)].symbol().to_string()).collect();
            (row, buf, app.view.hits.new_tab)
        };
        type Layout = (&'static str, u16, fn(&mut App));
        let layouts: [Layout; 5] = [
            ("sidebar", 120, |_| {}),
            ("logo", 120, |a| (a.graphics, a.caps.mux) = (true, false)),
            ("rail", 120, |a| a.sidebar = false),
            ("no sidebar", 28, |a| a.sidebar = false),
            ("tree zoom", 120, |a| {
                a.toggle_tree();
                a.set_tree_zoom(true);
            }),
        ];
        for (tag, w, set) in layouts {
            let mut app = with_one_space();
            set(&mut app);
            let (row, _, _) = top(&mut app, w);
            assert!(!row.contains('@'), "{tag}: this Mac's own window has no badge: {row:?}");

            app.caps.machine = Some("studio".into());
            let (row, buf, plus) = top(&mut app, w);
            let at = row.find("@ studio").unwrap_or_else(|| panic!("{tag}: no badge in {row:?}"));
            let x = row[..at].chars().count() as u16;
            assert_eq!(x + 8 + crate::ui::TEXT_INSET, w, "{tag}: right-aligned, where the right-hand labels end");
            assert!((x..x + 8).all(|c| buf[(c, 0)].fg == app.theme.warn), "{tag}: in warn");
            if let Some(p) = plus {
                assert!(p.right() < x, "{tag}: the + button {p:?} stops short of the badge at {x}");
            }
            assert!(app.view.hits.tabs.iter().all(|(r, _)| r.right() < x), "{tag}: no tab under the badge");
        }

        // Too narrow for the whole name: cut, never over the sidebar's side of the row.
        let mut app = with_one_space();
        app.sidebar = false;
        app.caps.machine = Some("a-machine-with-a-long-name".into());
        let (row, _, plus) = top(&mut app, 20);
        assert!(row.starts_with("@ a-machine-with-") && plus.is_none(), "{row:?}");
    }

    #[test]
    fn shift_option_and_an_arrow_walk_the_areas_both_ways() {
        let mut app = with_one_space();
        assert_eq!(app.focus, Focus::Panes, "the panes start with the keys");

        app.key(shift_alt(KeyCode::Left));
        assert_eq!(app.focus, Focus::Sidebar, "left of the panes is the sidebar");
        app.key(shift_alt(KeyCode::Right));
        assert_eq!(app.focus, Focus::Panes, "and right again comes back");

        // nothing to move to above the topmost pane, so the step leaves the panes altogether
        app.key(shift_alt(KeyCode::Up));
        assert_eq!(app.focus, Focus::Tabs, "above the panes is the tab bar");
        app.key(shift_alt(KeyCode::Down));
        assert_eq!(app.focus, Focus::Panes, "and down comes back");
    }

    #[test]
    fn option_and_a_letter_opens_the_thing_it_is_named_after() {
        // latin and cyrillic sit on the same physical keys, so both reach the same thing
        for c in ['t', 'е'] {
            let mut app = with_one_space();
            app.key(alt(c));
            assert!(app.tree().is_some(), "⌥+T opened the tree, pressed as {c:?}");
        }
        for c in ['k', 'л'] {
            let mut app = with_one_space();
            app.key(alt(c));
            assert!(matches!(app.overlay, Overlay::Keys(_)), "⌥+K, pressed as {c:?}");
        }
        for c in ['m', 'ь'] {
            let mut app = with_one_space();
            app.key(alt(c));
            assert!(matches!(app.overlay, Overlay::Menu(..)), "⌥+M, pressed as {c:?}");
        }

        let mut app = with_one_space();
        app.key(alt('2'));
        assert_eq!(app.space_mut().unwrap().active_tab, 1, "option and a digit is still the tab");

        let mut app = with_one_space();
        app.key(alt('y'));
        assert!(app.tree().is_none() && matches!(app.overlay, Overlay::None), "a letter bound to nothing does nothing");
    }

    #[test]
    fn a_pane_with_subagents_running_is_not_idle() {
        use crate::term::AgentState::*;
        assert_eq!(with_subagents(Some(Idle), true), Some(Working), "the turn ended, the work did not");
        assert_eq!(with_subagents(Some(Idle), false), Some(Idle), "nothing running, nothing to hide");
        assert_eq!(with_subagents(Some(Blocked), true), Some(Blocked), "blocked is about the human and wins");
        assert_eq!(with_subagents(Some(Working), true), Some(Working));
        assert_eq!(with_subagents(None, true), None, "no agent in the pane at all");
    }

    /// A pane with an agent in it and no process behind it: its pty reads /dev/null.
    pub(super) fn agent_pane(app: &App, id: PaneId, activity: crate::hook::Activity) -> Pane {
        use std::os::fd::IntoRawFd;
        let fd = std::fs::File::open("/dev/null").unwrap().into_raw_fd();
        Pane {
            id,
            term: Term::new(80, 24, 100),
            pty: Pty::adopt(id, fd, None, 80, 24, app.bell.clone(), None).unwrap(),
            cwd: PathBuf::from("/"),
            argv: Vec::new(),
            label: None,
            agent_session: None,
            agent: Some("claude".into()),
            awaited: None,
            came: Instant::now(),
            left: None,
            seen: None,
            cut: None,
            command: "claude".into(),
            activity,
            activity_key: [None, None],
            mouse_left_on: false,
            stopping: None,
            isolation: Default::default(),
            unanswered: None,
            behind: false,
        }
    }

    #[test]
    fn the_pane_s_cursor_hides_while_a_menu_is_open() {
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, Default::default());
        app.spaces[0].tabs[0].panes.insert(1, pane);
        let visible = |app: &mut App| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
            term.draw(|f| {
                crate::ui::frame(f, app);
            })
            .unwrap();
            term.backend().cursor_visible()
        };
        assert!(visible(&mut app), "the pane's cursor shows");
        app.overlay = app.global_menu((1, 1));
        assert!(!visible(&mut app), "not through the menu");
    }

    /// Takes the workers' results until `done` holds; a result is waited on, never assumed.
    fn until(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> bool) -> bool {
        let t = Instant::now();
        let mut changed = false;
        while !done(app) {
            assert!(t.elapsed() < Duration::from_secs(10), "no {what}");
            std::thread::sleep(Duration::from_millis(5));
            changed |= app.take_results();
        }
        changed
    }

    /// A frame as the loop draws it: its text, and the bytes that go out after it.
    fn frame(app: &mut App) -> (String, Vec<u8>) {
        let h = app.screen.height.max(30);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, h)).unwrap();
        app.sync_tree();
        let mut out = Vec::new();
        term.draw(|f| out = crate::ui::frame(f, app).screen).unwrap();
        let buf = term.backend().buffer().clone();
        ((0..h).map(|y| (0..160).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect(), out)
    }

    fn screen(app: &mut App) -> String {
        frame(app).0
    }

    #[test]
    fn a_client_that_shows_pixels_attaching_later_still_gets_the_image() {
        let dir = std::env::temp_dir().join(format!("nerd-app-kitty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ppm = b"P6 3 2 255\n".to_vec();
        ppm.extend([200u8; 18]);
        std::fs::write(dir.join("a.ppm"), ppm).unwrap();
        let made = std::process::Command::new("/usr/bin/sips").args(["-s", "format", "jpeg"]).arg(dir.join("a.ppm")).arg("--out").arg(dir.join("a.jpg")).output();
        assert!(made.is_ok_and(|o| o.status.success()), "sips makes a jpeg");
        std::fs::remove_file(dir.join("a.ppm")).unwrap();
        let mut app = App::new(Config::default());
        let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::new(), isolation_new: None };
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
        app.screen = Rect::new(0, 0, 160, 30);
        app.caps.mux = true;
        app.toggle_tree();
        until(&mut app, "blocks", |a| screen(a).contains("jpeg, 3×2") && screen(a).contains("tmux carries no images"));
        // Now a terminal that draws images takes the screen: the PNG is made for it, and sent.
        (app.graphics, app.caps.mux) = (true, false);
        until(&mut app, "kitty bytes", |a| String::from_utf8_lossy(&frame(a).1).contains("a=T,f=100,i=1"));
        // A menu over the preview: the picture goes while it is open, and comes back after.
        app.overlay = app.global_menu((1, 1));
        assert!(String::from_utf8_lossy(&frame(&mut app).1).contains("a=d,d=i,i=1"), "the picture goes under a menu");
        let next = String::from_utf8_lossy(&frame(&mut app).1).into_owned();
        assert!(!next.contains("a=T") && !next.contains("a=d,d=i,i=1"), "and is neither encoded nor deleted again while the menu stays");
        app.overlay = Overlay::None;
        assert!(String::from_utf8_lossy(&frame(&mut app).1).contains("a=T,f=100,i=1"), "and is sent again once it closes");
        // The notice card is no window, but the picture would cover it just the same.
        app.notice = Some("the server on studio stopped".into());
        let (shown, out) = frame(&mut app);
        assert!(shown.contains("the server on studio stopped"), "the card is drawn: {shown}");
        assert!(String::from_utf8_lossy(&out).contains("a=d,d=i,i=1"), "the picture goes under the notice card");
        app.notice = None;
        assert!(String::from_utf8_lossy(&frame(&mut app).1).contains("a=T,f=100,i=1"), "and is sent again once it closes");
        let rows = std::mem::replace(&mut app.sidebar, false);
        let _ = frame(&mut app);
        app.stand("upgrading with Homebrew…".into(), None);
        let (shown, out) = frame(&mut app);
        assert!(shown.contains("upgrading with Homebrew…") && !String::from_utf8_lossy(&out).contains("a=d,d=i,i=1"), "a run's card stands beside the picture: {shown}");
        app.unstand(None);
        app.sidebar = rows;
        let _ = frame(&mut app);
        // Another space, with no tree of its own: the picture goes, and comes back with its space.
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        app.active = 1;
        assert!(String::from_utf8_lossy(&frame(&mut app).1).contains("a=d,d=i,i=1"), "the picture goes with the space that showed it");
        app.active = 0;
        assert!(String::from_utf8_lossy(&frame(&mut app).1).contains("a=T,f=100,i=1"), "and is sent again once it shows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A state folder and a HOME of this test's own: the release answer lives next to config.json.
    fn with_release_home(tag: &str, f: impl FnOnce()) {
        crate::session::tests::with_temp_state_dir(tag, || {
            let old = crate::paths::TEST_HOME.with(|h| h.replace(Some(crate::paths::test_dir(tag))));
            f();
            crate::paths::TEST_HOME.with(|h| h.replace(old));
        });
    }

    /// The broker's run ended, leaving `said`.
    fn release_ends(app: &mut App, said: crate::release::Said) {
        let (id, _) = app.release_job.expect("a release run");
        crate::release::leave(&said).unwrap();
        app.exec_note(crate::broker::ExecNote::Exited { id, how: None });
    }

    fn found(tag: &str) -> crate::release::Found {
        crate::release::Found { tag: tag.into(), notes: vec!["Added".into(), "- a thing".into()], newer: true, blocked: None, brew: false }
    }

    #[test]
    fn a_new_release_is_installed_only_from_nerd_s_own_window_on_this_mac() {
        use crate::release::Said;
        with_release_home("release-window", || {
            let mut app = with_one_space();
            app.overlay = app.run_action(Action::CheckRelease, &MenuCtx::Global);
            assert!(matches!(app.release_job, Some((_, ReleaseAsk::Menu))) && app.toast.as_deref() == Some("asking GitHub for the newest release…"));
            release_ends(&mut app, Said::Found(found("v9.0.0")));
            assert!(app.release_job.is_none());
            let Overlay::Confirm(c, Pending::ReleaseInstall(tag)) = &app.overlay else { panic!("the window shows the release") };
            assert_eq!(tag, "v9.0.0");
            assert_eq!(app.toast, None, "the asking card goes when the window opens");
            let body = c.body_lines(200).join("\n");
            assert!(body.contains("nerd 9.0.0 is out") && body.contains("checksum") && body.contains("- a thing"), "{body}");

            let go = crate::paths::state_root().join("release-install");
            app.client_inside = true;
            app.perform(Pending::ReleaseInstall("v9.0.0".into()));
            assert_eq!(app.notice.take().as_deref(), Some(super::mail::INSIDE_REFUSED));
            (app.client_inside, app.caps.bye) = (false, true);
            app.perform(Pending::ReleaseInstall("v9.0.0".into()));
            assert!(app.notice.take().is_some_and(|n| n.contains("run nerd --check-update in a terminal there")));
            assert!(!go.exists() && app.release_job.is_none(), "neither a window in a pane nor one from another Mac installs");

            app.caps.bye = false;
            app.perform(Pending::ReleaseInstall("v9.0.0".into()));
            assert_eq!(std::fs::read_to_string(&go).unwrap(), "v9.0.0", "the click names what the run may install");
            assert!(matches!(app.release_job, Some((_, ReleaseAsk::Install))));
            release_ends(&mut app, Said::Installed("nerd 9.0.0 (abc)".into()));
            assert_eq!(app.toast.as_deref(), Some("nerd 9.0.0 (abc) installed in ~/.local/bin"));

            app.overlay = app.check_release();
            release_ends(&mut app, Said::Found(crate::release::Found { brew: true, ..found("v9.2.0") }));
            let Overlay::Confirm(c, Pending::ReleaseInstall(tag)) = &app.overlay else { panic!("the window shows the release") };
            assert_eq!(tag, "v9.2.0");
            let body = c.body_lines(200).join(" ");
            assert!(body.contains("Upgrade downloads it from GitHub, checks it against nerd's release key and has Homebrew install it"), "{body}");
            let screen = Rect::new(0, 0, 120, 40);
            let mut buf = ratatui::buffer::Buffer::empty(screen);
            c.draw(&mut buf, screen, &crate::render::Theme::dark());
            let drawn: String = buf.content().iter().map(|c| c.symbol()).collect();
            assert!(!body.contains("~/.local/bin") && drawn.contains(" upgrade with Homebrew "), "click_yes drops [Enter] from the shown label");
            app.perform(Pending::ReleaseInstall("v9.2.0".into()));
            assert_eq!(app.standing(), Some("upgrading with Homebrew…"));
            release_ends(&mut app, Said::Installed("nerd 9.2.0".into()));
            assert_eq!((app.standing(), app.toast.as_deref()), (None, Some("nerd 9.2.0 installed with Homebrew")));

            app.overlay = app.check_release();
            release_ends(&mut app, Said::Failed("could not reach GitHub: (6) no host".into()));
            assert_eq!(app.notice.take().as_deref(), Some("could not reach GitHub: (6) no host"), "asked from the menu, a failure is said");

            app.overlay = app.check_release();
            release_ends(&mut app, Said::Found(crate::release::Found { blocked: Some("nerd was installed with Homebrew: run brew update && brew upgrade nerd".into()), ..found("v9.0.0") }));
            let Overlay::Confirm(c, Pending::ReleaseInstall(_)) = &app.overlay else { panic!("told, with skip as its only choice") };
            assert!(c.body_lines(200).join(" ").contains("run brew update && brew upgrade nerd"));
            press(&mut app, KeyCode::Char('y'));
            assert!(app.release_job.is_none() && app.overlay.is_open(), "y installs nothing over Homebrew");
            press(&mut app, KeyCode::Char('s'));
            assert!(app.toast.take().is_some_and(|t| t.contains("skipped")), "s skips it");
            app.overlay = app.check_release();
            release_ends(&mut app, Said::Found(crate::release::Found { blocked: Some("nerd was installed with Homebrew: run brew update && brew upgrade nerd".into()), ..found("v9.0.1") }));
            press(&mut app, KeyCode::Enter);
            assert!(!app.overlay.is_open() && app.toast.is_none() && crate::release::skipped().as_deref() != Some("v9.0.1"), "Enter only closes it");
            app.overlay = app.check_release();
            release_ends(&mut app, Said::Found(crate::release::Found { newer: false, ..found("v0.1.0") }));
            let Overlay::Confirm(c, Pending::Dismiss) = &app.overlay else { panic!("only told") };
            assert!(c.body_lines(200).join(" ").starts_with("Nothing newer: the newest release is nerd 0.1.0"));
        });
    }

    #[test]
    fn an_upgrade_is_said_until_it_ends_and_a_second_click_names_it() {
        use crate::release::Said;
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        const LINE: &str = "upgrading with Homebrew…";
        let close = |app: &mut App| {
            app.card_closed = None;
            let _ = screen(app);
            let x = app.view.hits.notice_close.expect("a ×");
            app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x.x + 1, row: x.y, modifiers: KeyModifiers::NONE }, app.screen);
        };
        with_release_home("release-standing", || {
            let mut app = with_one_space();
            // Skipped earlier, so it is not kept as news: the words still name Homebrew.
            crate::release::skip("v9.2.0").unwrap();
            app.overlay = app.check_release();
            release_ends(&mut app, Said::Found(crate::release::Found { brew: true, ..found("v9.2.0") }));
            assert!(app.release_found.is_none());
            app.overlay = Overlay::None;
            app.perform(Pending::ReleaseInstall("v9.2.0".into()));
            assert!(screen(&mut app).contains(LINE));

            press(&mut app, KeyCode::Char('x'));
            app.paste("text");
            let sidebar = app.sidebar;
            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
            assert_ne!(app.sidebar, sidebar, "Option and S did its work");
            assert!(screen(&mut app).contains(LINE));
            let card = app.view.hits.notice.expect("a card");
            app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: card.x + 3, row: card.y + 1, modifiers: KeyModifiers::NONE }, app.screen);
            assert!(matches!(&app.overlay, Overlay::Confirm(c, Pending::Dismiss) if c.body_lines(80).join(" ").contains(LINE)), "a click opens it in full");
            press(&mut app, KeyCode::Esc);
            assert!(screen(&mut app).contains(LINE), "and leaves it");
            app.toast = Some("copied".into());
            assert!(!screen(&mut app).contains(LINE), "a message said meanwhile goes over it");
            app.tick_cfg();
            app.toast_since = app.toast_since.take().map(|(t, at)| (t, at - super::lifecycle::toast_time("copied")));
            app.tick_cfg();
            assert!(screen(&mut app).contains(LINE), "neither a key nor time takes it away");

            app.overlay = app.check_release();
            assert_eq!(app.notice.as_deref(), Some("nerd is upgrading with Homebrew; the answer comes here"));
            close(&mut app);
            assert!(screen(&mut app).contains(LINE), "× closes only what it stands on");
            close(&mut app);
            assert!(!screen(&mut app).contains(LINE) && app.release_job.is_some(), "put away, the upgrade goes on");

            release_ends(&mut app, Said::Failed("Homebrew: no".into()));
            assert_eq!((app.standing(), app.notice.as_deref()), (None, Some("Homebrew: no")));
            app.notice = None;
            app.perform(Pending::ReleaseInstall("v9.2.0".into()));
            release_ends(&mut app, Said::Installed("nerd 9.2.0".into()));
            assert_eq!(app.toast.take().as_deref(), Some("nerd 9.2.0 installed with Homebrew"));

            app.overlay = app.release_window(found("v9.3.0"));
            app.overlay = Overlay::None;
            app.perform(Pending::ReleaseInstall("v9.3.0".into()));
            assert!(screen(&mut app).contains("downloading the release…"));
            app.perform(Pending::ReleaseInstall("v9.3.0".into()));
            assert_eq!(app.notice.take().as_deref(), Some("nerd is downloading the release; the answer comes here"));
            release_ends(&mut app, Said::Installed("nerd 9.3.0".into()));
            assert!(app.standing().is_none());

            app.overlay = app.check_release();
            app.overlay = app.check_release();
            assert_eq!(app.notice.as_deref(), Some("nerd is already asking GitHub; the answer comes here"));
        });
    }

    #[test]
    fn an_install_outlives_an_update_and_a_lost_end_is_still_told() {
        use crate::release::Said;
        with_release_home("release-handover", || {
            let mut old = with_one_space();
            old.overlay = old.release_window(crate::release::Found { brew: true, ..found("v9.2.0") });
            old.perform(Pending::ReleaseInstall("v9.2.0".into()));
            let handed = old.installing().expect("a running install is handed over");
            let h: crate::session::Handover = serde_json::from_value(serde_json::json!({"snapshot": {"version": 2, "spaces": []}, "panes": [], "broker_fd": 3, "listener_fd": 4, "client": null, "installing": handed})).unwrap();
            let adopted = || {
                let mut app = with_one_space();
                app.adopt(&h, &[]);
                assert_eq!((app.standing(), app.release_job), (Some("upgrading with Homebrew…"), Some((handed.0, ReleaseAsk::Install))));
                app
            };
            let mut app = adopted();
            release_ends(&mut app, Said::Installed("nerd 9.2.0".into()));
            assert_eq!((app.standing(), app.toast.as_deref()), (None, Some("nerd 9.2.0 installed with Homebrew")));

            // Its end went to the build before.
            let mut app = adopted();
            app.settle_release(false);
            assert!(app.standing().is_some(), "still running");
            crate::release::leave(&Said::Installed("nerd 9.2.0".into())).unwrap();
            app.tick_release();
            assert_eq!((app.standing(), app.toast.as_deref()), (None, Some("nerd 9.2.0 installed with Homebrew")));

            let mut app = adopted();
            app.settle_release(true);
            assert!(app.standing().is_none() && app.release_job.is_none() && app.notice.as_deref().is_some_and(|n| n.contains("helper ended")));

            app.release_unheard = true;
            crate::release::leave(&Said::Failed("an older run".into())).unwrap();
            app.overlay = app.check_release();
            app.settle_release(false);
            assert!(app.release_job.is_some(), "what an older run left is not this one's answer");
            crate::release::leave(&Said::Failed("a check from before an update".into())).unwrap();
            app.settle_release(false);
            assert!(app.release_job.is_some(), "a run of this build ends by its note");
            assert!(app.installing().is_none(), "a check is not handed over");
        });
    }

    #[test]
    fn the_daily_check_runs_once_a_day_when_allowed_and_is_quiet_about_a_skipped_release() {
        use crate::release::Said;
        with_release_home("release-daily", || {
            let mut app = with_one_space();
            app.tick_release();
            assert!(app.release_job.is_none(), "not asked yet: no check");
            crate::release::set_daily(true).unwrap();
            app.tick_release();
            assert!(app.release_job.is_none(), "at most every ten minutes");
            app.overlay = app.release_window(found("v9.0.0"));
            app.release_at = Instant::now() - RELEASE_EVERY;
            app.tick_release();
            assert!(app.release_job.is_none(), "not while the release window is open: its install would be refused");
            app.overlay = Overlay::None;
            app.tick_release();
            assert!(matches!(app.release_job, Some((_, ReleaseAsk::Daily))), "at the next tick once it is closed");
            release_ends(&mut app, Said::Failed("could not reach GitHub".into()));
            assert!(app.notice.is_none() && app.toast.is_none(), "a daily failure is only logged");
            app.release_at = Instant::now() - RELEASE_EVERY;
            app.tick_release();
            assert!(app.release_job.is_none(), "once a day, failed or not");

            app.perform_other(Pending::ReleaseInstall("v9.0.0".into()));
            assert_eq!(crate::release::skipped().as_deref(), Some("v9.0.0"));
            app.toast = None;
            app.release_job = Some((7, ReleaseAsk::Daily));
            release_ends(&mut app, Said::Found(found("v9.0.0")));
            assert!(app.toast.is_none() && app.standing().is_none(), "a skipped release is not said again");
            app.release_job = Some((8, ReleaseAsk::Daily));
            release_ends(&mut app, Said::Found(found("v9.1.0")));
            assert_eq!(app.standing(), Some("nerd 9.1.0 is out"));
            let marked = |app: &App| matches!(app.global_menu((0, 0)), Overlay::Menu(m, _) if m.items.iter().any(|i| i.mark && i.label == "Check for a new release…"));
            assert!(marked(&app), "the menu is marked too");
            app.overlay = app.notice_window();
            assert!(matches!(&app.overlay, Overlay::Confirm(_, Pending::ReleaseInstall(t)) if t == "v9.1.0"), "the card opens the window");
            app.perform_other(Pending::ReleaseInstall("v9.1.0".into()));
            assert!(!marked(&app), "skipped, the mark goes");
        });
    }

    #[test]
    fn a_release_already_installed_at_the_server_s_path_is_left_to_update() {
        use crate::release::Said;
        with_release_home("release-on-disk", || {
            let mut app = with_one_space();
            let marked = |app: &App, label: &str| matches!(app.global_menu((0, 0)), Overlay::Menu(m, _) if m.items.iter().any(|i| i.mark && i.label == label));
            app.release_job = Some((7, ReleaseAsk::Daily));
            release_ends(&mut app, Said::Found(found("v9.1.0")));
            assert!(marked(&app, "Check for a new release…"), "found before brew upgrade: news");
            // brew upgrade: the build at the server's path is that release now.
            assert!(app.new_build("nerd 9.1.0 (abc, 2026-11-03 12:00)".into(), Vec::new()));
            assert!(marked(&app, "Update…") && !marked(&app, "Check for a new release…"), "Update… holds it; Check no longer offers it");
            app.toast = None;
            app.release_job = Some((8, ReleaseAsk::Daily));
            release_ends(&mut app, Said::Found(found("v9.1.0")));
            assert!(app.toast.is_none() && !marked(&app, "Check for a new release…"), "the daily check shows no card for it");
            app.overlay = app.check_release();
            release_ends(&mut app, Said::Found(crate::release::Found { newer: false, ..found("v9.1.0") }));
            let Overlay::Confirm(c, Pending::Dismiss) = &app.overlay else { panic!("only told") };
            let body = c.body_lines(200).join(" ");
            assert!(body.contains("nerd 9.1.0 (abc, 2026-11-03 12:00) is already installed here: Update… switches"), "{body}");
            app.new_build("nerd 9.0.5 (def)".into(), Vec::new());
            app.release_job = Some((9, ReleaseAsk::Daily));
            release_ends(&mut app, Said::Found(found("v9.1.0")));
            assert!(marked(&app, "Check for a new release…"), "an older build on disk leaves the release news");
        });
    }

    #[test]
    fn the_first_window_asks_once_and_only_nerd_s_own_window_answers() {
        with_release_home("release-ask", || {
            let mut app = with_one_space();
            app.client_inside = true;
            app.offer_release_check();
            assert!(!app.overlay.is_open(), "never asked in a window inside a pane");
            app.client_inside = false;
            app.cfg_broken = true;
            app.offer_release_check();
            assert!(!app.overlay.is_open(), "nor with a config.json that does not parse");
            app.cfg_broken = false;

            app.overlay = app.tmux_offer();
            app.offer_release_check();
            app.tick_release();
            assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::LeaveTmux | Pending::CopyResumeCommand)), "the window's first dialog stays");
            app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            app.tick_release();
            let Overlay::Confirm(c, Pending::ReleaseDaily) = &app.overlay else { panic!("asked once that dialog is closed") };
            assert_eq!(c.title, "Check for new releases");
            app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert_eq!(crate::release::daily(), None, "Esc asks again with the next window");
            app.offer_release_check();
            press(&mut app, KeyCode::Char('d'));
            assert_eq!(crate::release::daily(), Some(false), "the third button's own letter says no");
            std::fs::remove_file(crate::release::check_path()).unwrap();
            app.offer_release_check();
            click_yes(&mut app);
            assert_eq!(crate::release::daily(), Some(true));
            assert!(!app.overlay.is_open());
            app.offer_release_check();
            assert!(!app.overlay.is_open(), "answered once on this Mac");

            let choose = |app: &mut App| {
                let mut s = crate::settings::Settings::new(&app.cfg);
                s.choose("Check for new releases");
                let mut cfg = app.cfg.clone();
                let out = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut cfg);
                app.settings_outcome(s, out);
            };
            choose(&mut app);
            assert_eq!(crate::release::daily(), Some(false), "Settings turns it off");
            app.client_inside = true;
            choose(&mut app);
            assert_eq!(crate::release::daily(), Some(false), "unchanged from a window inside a pane");
            assert_eq!(app.notice.as_deref(), Some(super::mail::INSIDE_REFUSED));
        });
    }

    #[test]
    fn an_update_card_opens_the_update_window_and_a_skipped_build_is_not_said_again() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        crate::session::tests::with_temp_state_dir("update-card", || {
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 160, 40);
            app.update_available = true;
            app.update_info = "nerd 0.6.0 (d987588, 2026-09-30 23:55)".into();
            app.update_changes = vec![vec!["Added".into(), "a clock setting".into()], vec!["Fixed".into(), "tabs keep their place".into()]];
            app.card_with_more("Update available".into(), More::Update);
            let s = screen(&mut app);
            assert!(s.contains("Update available … more") && !s.contains("0.6.0"), "short, no version: {s}");
            let card = app.view.hits.notice.expect("a card");
            let click = |r: Rect| MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x + 2, row: r.y + 1, modifiers: KeyModifiers::NONE };
            app.mouse(click(card), app.screen);
            let Overlay::Confirm(c, Pending::Update) = &app.overlay else { panic!("the card opens the update window") };
            assert_eq!(c.title, "Update nerd");
            let body = c.body_lines(200).join("\n");
            assert!(body.contains("Running") && body.contains("Available  nerd 0.6.0 (d987588") && body.contains("Added      a clock setting") && body.contains("Fixed      tabs keep their place"), "{body}");
            let s = screen(&mut app);
            assert!(s.contains("[Enter] update now") && s.contains("[Esc] later") && s.contains("[s] skip this build"), "{s}");

            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
            assert!(matches!(app.overlay, Overlay::None) && app.update_skipped && !app.upgrade);
            assert_eq!(std::fs::read_to_string(crate::paths::state_root().join("update-skipped")).unwrap(), app.update_info);
            let marked = |app: &App| {
                let Overlay::Menu(m, _) = app.global_menu((1, 1)) else { panic!("a menu") };
                m.items.iter().find(|i| i.label == "Update…").expect("Update…").mark
            };
            assert!(!marked(&app), "no mark for a skipped build");
            app.update_skipped = false;
            assert!(marked(&app), "the mark shows for one not skipped");
            app.update_skipped = true;

            // After the update: the version, and what it brought.
            app.updated_changes = Some(vec![vec!["Added".into(), "a clock setting".into()]]);
            app.card_with_more(format!("Updated to {}", crate::changes::short_version()), More::Updated);
            let s = screen(&mut app);
            assert!(s.contains("Updated to nerd ") && s.contains("… more"), "{s}");
            let card = app.view.hits.notice.expect("a card");
            app.mouse(click(card), app.screen);
            let Overlay::Confirm(c, Pending::Dismiss) = &app.overlay else { panic!("what is new") };
            assert!(c.title.starts_with("Updated to nerd ") && c.body_lines(200).join("\n").contains("a clock setting"));
            let s = screen(&mut app);
            assert!(s.contains("[Esc] close") && !s.contains("[Enter]"), "a window that only tells: {s}");

            // Another card later is a plain one again.
            app.overlay = Overlay::None;
            app.toast = Some("copied".into());
            let s = screen(&mut app);
            assert!(s.contains("copied") && !s.contains("… more"), "{s}");
        });
    }

    #[test]
    fn a_long_notice_is_cut_on_its_card_and_read_whole_in_a_window() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = with_one_space();
        app.screen = Rect::new(0, 0, 160, 30);
        let long = format!("new build installed: {}, choose Update in the menu", "x".repeat(120));
        app.notice = Some(long.clone());
        let s = screen(&mut app);
        let top = s.lines().next().unwrap_or_default();
        assert!(!top.contains("new build"), "the top row keeps its tabs: {top}");
        assert!(s.contains("new build installed: ") && s.contains("… more") && s.contains("×"), "{s}");
        let card = app.view.hits.notice.expect("a card");
        assert!(card.width <= 64 && card.y >= 1, "below the top row: {card:?}");
        let click = |r: Rect| MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x + 2, row: r.y + 1, modifiers: KeyModifiers::NONE };
        app.mouse(click(card), app.screen);
        let Overlay::Confirm(c, Pending::Dismiss) = &app.overlay else { panic!("the card opens the whole text") };
        assert_eq!(c.title, "What went wrong");
        assert_eq!(c.body_lines(200).join(" "), long);
        assert!(app.notice.is_none(), "read, it is gone");

        app.overlay = Overlay::None;
        app.notice = Some("short".into());
        let _ = screen(&mut app);
        let close = app.view.hits.notice_close.expect("a ×");
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: close.x + 1, row: close.y, modifiers: KeyModifiers::NONE }, app.screen);
        assert!(app.notice.is_none() && matches!(app.overlay, Overlay::None), "× closes it");
    }

    #[test]
    fn the_card_leaves_the_pane_frame_in_sight_and_is_there_in_a_narrow_window() {
        for w in [160u16, 50, 36] {
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, w, 20);
            app.notice = Some(if w == 36 { "ok" } else { "config failed to save: disk full" }.into());
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 20)).unwrap();
            term.draw(|f| {
                crate::ui::frame(f, &mut app);
            })
            .unwrap();
            let card = app.view.hits.notice.unwrap_or_else(|| panic!("no card at {w} columns"));
            let body = crate::ui::areas(&app, app.screen).body;
            assert!(card.y > body.y, "the pane's top line stays: {card:?} at {w}");
            assert!(card.right() + 3 <= app.screen.right(), "the pane's right edge stays: {card:?} at {w}");
        }
    }

    #[test]
    fn the_pointer_is_a_hand_over_the_notice_card() {
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, Default::default());
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.notice = Some("config failed to save: disk full, and more words to cut it short".into());
        let _ = screen(&mut app);
        let (card, close) = (app.view.hits.notice.expect("a card"), app.view.hits.notice_close.expect("a ×"));
        for (x, y) in [(card.x + 2, card.y + 1), (close.x + 1, close.y), (card.right() - 1, card.y)] {
            assert_eq!(app.pointer_at(app.screen, x, y), crate::pointer::POINTER, "at {x},{y}");
        }
        assert_eq!(app.pointer_at(app.screen, card.x - 3, card.y + 1), crate::pointer::TEXT, "the pane beside it is text");
    }

    #[test]
    fn a_neutral_message_leaves_by_itself() {
        let mut app = with_one_space();
        app.toast = Some("copied".into());
        app.tick_cfg();
        assert!(app.toast.is_some());
        app.toast_since = app.toast_since.take().map(|(t, at)| (t, at - super::lifecycle::toast_time("copied")));
        app.tick_cfg();
        assert!(app.toast.is_none());
    }

    #[test]
    fn invisible_and_bidi_characters_are_never_drawn_and_the_real_path_is_kept() {
        let dir = std::env::temp_dir().join(format!("nerd-app-spoof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let name = "a\u{200B}b\u{202E}c.txt";
        std::fs::write(dir.join(name), "x").unwrap();
        std::fs::write(dir.join("\u{1F469}\u{200D}\u{1F4BB}.txt"), "x").unwrap();
        let mut app = App::new(Config::default());
        let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::new(), isolation_new: None };
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
        app.screen = Rect::new(0, 0, 160, 30);
        app.toggle_tree();
        app.notice = Some("x\u{202E}y\u{200B}z".into());
        until(&mut app, "the file", |a| screen(a).contains("abc.txt"));
        let s = screen(&mut app);
        assert!(!s.contains(['\u{200B}', '\u{202E}']), "{s}");
        assert!(s.contains("xyz"), "{s}");
        assert!(s.contains("\u{1F469}\u{200D}\u{1F4BB}"), "an emoji sequence keeps its joiner: {s}");
        let alt_i = KeyEvent::new(KeyCode::Char('i'), KeyModifiers::ALT);
        let view = std::mem::take(&mut app.view.tree);
        let mut paths = Vec::new();
        // Every row, whatever order the names sort in.
        for key in [KeyCode::Home, KeyCode::Down, KeyCode::Down] {
            app.tree_mut().unwrap().key(&view, KeyEvent::new(key, KeyModifiers::NONE));
            if let crate::tree::Outcome::InsertPath(p) = app.tree_mut().unwrap().key(&view, alt_i) {
                paths.push(p);
            }
        }
        assert!(paths.contains(&dir.canonicalize().unwrap().join(name)), "the path acted on keeps its name: {paths:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn after_the_prefix_the_tree_takes_its_option_keys_without_shift() {
        let dir = crate::paths::test_dir("prefix-tree");
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        let mut app = App::new(Config::default());
        let tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::new(), isolation_new: None };
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
        app.screen = Rect::new(0, 0, 160, 30);
        app.toggle_tree();
        until(&mut app, "the file", |a| screen(a).contains("f.txt"));
        app.focus = Focus::Tree;
        let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        app.key(ctrl_b);
        app.key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT));
        assert!(app.overlay.is_open(), "⌥+X, delete, asks first");
        app.overlay = Overlay::None;
        app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(!app.overlay.is_open(), "without the prefix the letter filters");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repo_whose_head_a_pane_made_a_fifo_is_not_asked_on_the_loop() {
        let dir = crate::git::tests::init_repo("app-fifo-head");
        let mut app = App::new(Config::default());
        app.learn_repo(&dir);
        assert!(app.repos[&dir].key.is_some(), "a plain repository is grouped");
        let fifo = crate::git::tests::init_repo("app-fifo-head-2");
        std::fs::remove_file(fifo.join(".git/HEAD")).unwrap();
        nix::unistd::mkfifo(&fifo.join(".git/HEAD"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let started = Instant::now();
        app.learn_repo(&fifo);
        assert!(started.elapsed() < Duration::from_secs(2), "git was not run: {:?}", started.elapsed());
        assert!(app.repos[&fifo].key.is_none() && app.repos[&fifo].branch.is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&fifo);
    }

    #[test]
    fn the_changes_view_shows_what_the_git_worker_found() {
        let dir = crate::git::tests::init_repo("app-changes");
        std::fs::write(dir.join("README.md"), "test\nchanged\n").unwrap();
        let mut app = App::new(Config::default());
        app.learn_repo(&dir);
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        app.screen = Rect::new(0, 0, 160, 30);
        app.toggle_tree();
        app.tree_mut().unwrap().set_view(crate::tree::View::Changes);
        assert!(until(&mut app, "marks", |a| a.tree().is_some_and(|t| t.wanted().is_some())), "the marks came back and redraw");
        let _ = screen(&mut app);
        until(&mut app, "diff", |a| screen(a).contains("+changed"));
        assert!(app.repos[&dir].branch.as_deref() == Some("main"), "the branch was read when the space opened");
        // The same marks again change nothing on screen.
        app.refresh_tree_marks();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!app.take_results(), "an answer that moved nothing does not redraw");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A preview worker that answers nothing and tells which files it was asked to load.
    fn recording_preview(app: &mut App) -> std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>> {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        app.preview = crate::worker::Worker::spawn(
            "recording",
            app.bell.clone(),
            move |jobs: Vec<PreviewAsk>| {
                for j in jobs {
                    if let PreviewAsk::Load(w, ..) = j {
                        log.lock().unwrap().push(w.path);
                    }
                }
                Vec::new()
            },
            |_| None,
        );
        asked
    }

    #[test]
    fn an_empty_diff_loads_the_file_only_while_it_is_still_wanted() {
        let dir = std::env::temp_dir().join(format!("nerd-empty-diff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["a.txt", "b.txt"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let mut app = with_one_space();
        app.spaces[0].cwd = dir.clone();
        app.toggle_tree();
        app.tree_mut().unwrap().set_view(crate::tree::View::Changes);
        let marks: HashMap<PathBuf, char> = [(dir.join("a.txt"), 'N'), (dir.join("b.txt"), 'N')].into();
        app.apply_git(GitFound::Marks(dir.clone(), marks));
        let asked = recording_preview(&mut app);
        let stale = app.tree().unwrap().wanted().unwrap();
        app.spaces[0].files.tree.as_mut().unwrap().key(&app.view.tree, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let now = app.tree().unwrap().wanted().unwrap();
        assert_ne!(stale.path, now.path);
        app.apply_git(GitFound::Diff(stale, String::new()));
        app.apply_git(GitFound::Diff(now.clone(), String::new()));
        let t = Instant::now();
        while asked.lock().unwrap().is_empty() {
            assert!(t.elapsed() < Duration::from_secs(5), "the wanted file was never asked for");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(*asked.lock().unwrap(), vec![now.path], "the stale one is not asked for");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_preview_whose_load_fails_says_so_and_is_not_waited_on() {
        let dir = std::env::temp_dir().join(format!("nerd-load-fails-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let mut app = App::new(Config::default());
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        app.screen = Rect::new(0, 0, 160, 30);
        app.preview = crate::worker::Worker::spawn("failing", app.bell.clone(), |_: Vec<PreviewAsk>| -> Vec<PreviewFound> { panic!("boom") }, preview_failed);
        app.toggle_tree();
        until(&mut app, "the failure", |a| screen(a).contains("the preview failed"));
        assert!(app.tree_mut().unwrap().next_ask().is_none(), "answered: nothing is asked again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A space on a fresh folder holding these files, its tree open.
    fn tree_on(tag: &str, files: &[(&str, &str)]) -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nerd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (f, body) in files {
            std::fs::write(dir.join(f), body).unwrap();
        }
        let dir = dir.canonicalize().unwrap();
        let mut app = App::new(Config::default());
        app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        app.screen = Rect::new(0, 0, 160, 30);
        (app, dir)
    }

    fn select(app: &mut App, p: &std::path::Path) {
        app.tree_mut().unwrap().select_path(p);
        screen(app);
    }

    #[test]
    fn a_selection_in_the_preview_stays_with_its_space() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let (mut app, a) = tree_on("preview-selection-space", &[("one.txt", "first line of the file\nsecond line\n")]);
        app.cfg.editor = "vim".into();
        app.spaces.push(Space { name: None, cwd: a.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        app.toggle_tree();
        until(&mut app, "the preview", |a| screen(a).contains("first line of the file"));
        let r = app.view.preview_rect.expect("the preview is drawn");
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (r.x + 4, r.y + 3));
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), (r.x + 10, r.y + 3));
        screen(&mut app);
        assert!(app.view.tree.selecting(), "a selection is being made in a's preview");
        app.active = 1;
        app.toggle_tree();
        screen(&mut app);
        assert!(!app.view.tree.selecting(), "b's preview shows none of it");
        app.active = 0;
        screen(&mut app);
        assert!(!app.view.tree.selecting(), "and it is gone when a shows again");
        let _ = std::fs::remove_dir_all(&a);
    }

    #[test]
    fn each_space_shows_its_own_tree_and_a_hidden_one_drops_its_answers_and_asks_again_when_shown() {
        let (mut app, a) = tree_on("tree-per-space-a", &[("one.txt", "first file"), ("two.txt", "second file")]);
        let b = a.with_file_name(format!("{}-b", a.file_name().unwrap().to_string_lossy()));
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("three.txt"), "third file").unwrap();
        app.spaces.push(Space { name: None, cwd: b.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        // Loads wait for the test's word, so an answer can arrive while its space is hidden.
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let loads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (asked, mut load) = (loads.clone(), preview_work());
        app.preview = crate::worker::Worker::spawn(
            "gated",
            app.bell.clone(),
            move |jobs: Vec<PreviewAsk>| {
                asked.fetch_add(jobs.iter().filter(|j| matches!(j, PreviewAsk::Load(..))).count(), std::sync::atomic::Ordering::SeqCst);
                let _ = gate.recv();
                load(jobs)
            },
            preview_failed,
        );
        let loaded = |n| {
            let t = Instant::now();
            while loads.load(std::sync::atomic::Ordering::SeqCst) < n {
                assert!(t.elapsed() < Duration::from_secs(5), "load {n} was never asked");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        app.toggle_tree();
        screen(&mut app);
        loaded(1);
        go.send(()).unwrap();
        until(&mut app, "a's first preview", |a| screen(a).contains("first file"));
        select(&mut app, &a.join("two.txt"));
        loaded(2);

        app.active = 1;
        assert!(!screen(&mut app).contains("two.txt"), "space b shows no tree");
        assert!(app.tree().is_none() && app.focus == Focus::Panes, "the keys left the tree b does not have");
        go.send(()).unwrap();
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(300) {
            app.take_results();
            std::thread::sleep(Duration::from_millis(10));
        }
        let hidden = app.spaces[0].files.tree.as_ref().unwrap();
        assert!(hidden.shown_preview().is_some_and(|p| p.path == a.join("one.txt")), "a's answer came while a was hidden: dropped");

        app.toggle_tree();
        screen(&mut app);
        loaded(3);
        go.send(()).unwrap();
        until(&mut app, "b's own tree", |a| screen(a).contains("third file"));
        assert_eq!(app.tree().and_then(|t| t.selected_path()), Some(b.join("three.txt").as_path()));

        app.active = 0;
        screen(&mut app);
        loaded(4);
        assert_eq!(app.tree().and_then(|t| t.selected_path()), Some(a.join("two.txt").as_path()), "a's tree is as a left it");
        go.send(()).unwrap();
        until(&mut app, "a asked again once shown", |a| screen(a).contains("second file"));
        assert!(app.spaces[1].files.tree.is_some(), "b's tree stays open while a shows");
        app.close_tree();
        assert!(app.tree().is_none() && app.spaces[1].files.tree.is_some(), "closing a's tree leaves b's");
        drop(go);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_public_built_in_view_replaces_the_plain_preview_and_other_files_ask_nothing() {
        let (mut app, dir) = tree_on("builtin-view", &[("a.csv", "name,n\na.rs,12\n"), ("b.txt", "plain words"), ("c.CSV", "x,y\n")]);
        std::fs::create_dir(dir.join("folder.csv")).unwrap();
        app.builtins = true;
        app.toggle_tree();
        select(&mut app, &dir.join("folder.csv"));
        assert!(app.files().and_then(|f| f.asked.as_ref()).is_none(), "a folder is never asked about");
        select(&mut app, &dir.join("a.csv"));
        until(&mut app, "the table", |a| screen(a).contains("a.rs │ 12"));
        assert!(screen(&mut app).contains("a.csv · 15B · csv table"), "{}", screen(&mut app));
        // A search hit shows its line in the plain preview: nothing is asked.
        {
            let view = std::mem::take(&mut app.view.tree);
            let t = app.tree_mut().unwrap();
            t.key(&view, KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT));
            for c in "a.rs".chars() {
                t.key(&view, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            t.key(&view, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            app.view.tree = view;
        }
        screen(&mut app);
        assert!(!app.tree().unwrap().whole_file() && app.tree().unwrap().selected_path() == Some(dir.join("a.csv").as_path()), "a hit is selected");
        assert!(app.files().and_then(|f| f.asked.as_ref()).is_none(), "a search hit is never asked about");
        app.spaces[0].files.tree.as_mut().unwrap().key(&app.view.tree, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        select(&mut app, &dir.join("b.txt"));
        assert!(app.files().and_then(|f| f.asked.as_ref()).is_none(), "no source previews .txt");
        until(&mut app, "the text", |a| screen(a).contains("plain words"));
        select(&mut app, &dir.join("c.CSV"));
        until(&mut app, "the upper-case one", |a| screen(a).contains("x │ y"));
        app.builtins = false;
        select(&mut app, &dir.join("a.csv"));
        assert!(app.files().and_then(|f| f.asked.as_ref()).is_none(), "with the built-ins off, master's preview");
        until(&mut app, "the plain csv", |a| screen(a).contains("name,n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_svg_shows_its_picture_and_next_view_its_source_which_stays_for_the_next_svg() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="8"><circle cx="6" cy="4" r="3"/></svg>"#;
        let (mut app, dir) = tree_on("svg-view", &[("a.svg", svg), ("b.svg", svg), ("c.svg", r#"<svg width="100%"/>"#)]);
        app.toggle_tree();
        select(&mut app, &dir.join("a.svg"));
        until(&mut app, "the picture", |a| screen(a).contains("a.svg · 97B · svg · picture"));
        assert_eq!(app.next_view_label(), "Next view: source");
        // the header names both views; a click on the other one switches, as the menu item and v do
        let views = app.view.tree.views.clone();
        assert_eq!(views.iter().map(|(_, i)| *i).collect::<Vec<_>>(), [1], "Source is the one to click: {views:?}");
        let r = views[0].0;
        assert_eq!(app.pointer_at(app.screen, r.x, r.y), crate::pointer::POINTER, "a view to click shows the pointer");
        assert_eq!(app.pointer_at(app.screen, r.x, r.y + 3), crate::pointer::TEXT, "the preview under it stays text");
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (r.x, r.y));
        until(&mut app, "the source", |a| screen(a).contains("· source") && screen(a).contains("1 <svg xmlns"));
        assert_eq!(app.view.tree.views.iter().map(|(_, i)| *i).collect::<Vec<_>>(), [0], "now Picture is the one to click");
        assert_eq!(app.next_view_label(), "Next view: picture");
        select(&mut app, &dir.join("b.svg"));
        until(&mut app, "the next svg's source", |a| screen(a).contains("b.svg · 97B") && screen(a).contains("· source"));
        select(&mut app, &dir.join("c.svg"));
        until(&mut app, "an svg it cannot size, the source asked for", |a| screen(a).contains("1 <svg width"));
        { let s = screen(&mut app); assert!(!s.contains("· source"), "no picture to go back to: no view\n{s}"); }
        select(&mut app, &dir.join("b.svg"));
        until(&mut app, "b's source", |a| screen(a).contains("1 <svg xmlns") && screen(a).contains("b.svg"));
        app.run_action(Action::NextView, &MenuCtx::Global);
        until(&mut app, "the picture again", |a| screen(a).contains("b.svg · 97B · svg · picture"));
        select(&mut app, &dir.join("c.svg"));
        until(&mut app, "an svg it cannot size", |a| screen(a).contains("1 <svg width"));
        assert!(!screen(&mut app).contains("· picture") && !screen(&mut app).contains("· source"), "plain text: no views");
        assert_eq!(app.next_view_label(), "Next view");
    }

    #[test]
    fn a_plugin_s_views_show_in_the_header_and_v_asks_for_the_next_one_which_stays_for_the_next_file() {
        crate::session::tests::with_temp_state_dir("preview-views", || {
            let pdir = crate::paths::state_root().join("plugins/viewer");
            std::fs::create_dir_all(&pdir).unwrap();
            let m = serde_json::json!({
                "name": "viewer", "title": "V", "exec": { "command": "sh", "args": ["x.sh"] },
                "events": ["preview_request"], "previews": [{ "extensions": ["xyz"] }]
            });
            std::fs::write(pdir.join("plugin.json"), m.to_string()).unwrap();
            crate::agents::reload();
            let (mut app, dir) = tree_on("plugin-views", &[("a.xyz", "alpha plain"), ("b.xyz", "beta plain")]);
            app.toggle_tree();
            select(&mut app, &dir.join("a.xyz"));
            let views = || vec![crate::proto::PreviewMode { id: "chat".into(), label: "Conversation".into() }, crate::proto::PreviewMode { id: "raw".into(), label: "Records".into() }];
            let answer = |req, text: &str, mode: &str| crate::proto::PluginMsg::Preview {
                req,
                lines: vec![vec![crate::proto::TextSpan { text: text.into(), role: "text".into() }]],
                cut: false,
                modes: views(),
                mode: mode.into(),
            };
            let req = app.files().and_then(|f| f.asked.as_ref()).unwrap().req;
            app.plugins.slot("viewer", answer(req, "as a chat", "chat"));
            let s = screen(&mut app);
            assert!(s.contains("as a chat") && s.contains("viewer · conversation · records"), "the views are named in the header: {s}");
            assert_eq!(app.next_view_label(), "Next view: records");

            // The menu item and v run the same; the key's mapping is checked in the tree's own test.
            app.run_action(Action::NextView, &MenuCtx::Global);
            assert_eq!(app.preview_modes.get("viewer").map(String::as_str), Some("raw"), "remembered for the plugin");
            let again = app.files().and_then(|f| f.asked.as_ref()).unwrap().req;
            assert!(again > req, "the file is asked for again, in that view");
            app.plugins.slot("viewer", answer(again, "as records", "raw"));
            let s = screen(&mut app);
            assert!(s.contains("as records") && s.contains("viewer · conversation · records"), "{s}");
            // a click on a view the header names picks it, as the menu item does
            let r = app.view.tree.views.iter().find(|(_, i)| *i == 0).expect("Conversation is clickable").0;
            mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (r.x, r.y));
            assert_eq!(app.preview_modes.get("viewer").map(String::as_str), Some("chat"));
            let again = app.files().and_then(|f| f.asked.as_ref()).unwrap().req;

            // A plugin that names a view it does not offer is refused, and an answer with one view shows no view at all.
            assert!(crate::slots::over_cap(&answer(again, "x", "table")).is_some());
            let one = crate::proto::PluginMsg::Preview { req: again, lines: vec![], cut: false, modes: vec![views().remove(0)], mode: "chat".into() };
            app.plugins.slot("viewer", one);
            assert!(!screen(&mut app).contains("· conversation") && app.preview_views().is_none(), "one view is no choice");
            let _ = std::fs::remove_dir_all(&dir);
            crate::agents::reload();
        });
    }

    #[test]
    fn a_plugins_preview_replaces_the_plain_one_only_while_its_file_is_still_wanted() {
        crate::session::tests::with_temp_state_dir("preview-plugin", || {
            let pdir = crate::paths::state_root().join("plugins/viewer");
            std::fs::create_dir_all(&pdir).unwrap();
            let m = serde_json::json!({
                "name": "viewer", "title": "V", "exec": { "command": "sh", "args": ["x.sh"] },
                "events": ["preview_request"], "previews": [{ "extensions": ["xyz"] }]
            });
            std::fs::write(pdir.join("plugin.json"), m.to_string()).unwrap();
            crate::agents::reload();
            let (mut app, dir) = tree_on("plugin-view", &[("a.xyz", "alpha plain"), ("b.xyz", "beta plain")]);
            // Slow plain loads, so an answer can come before one.
            let mut load = preview_work();
            app.preview = crate::worker::Worker::spawn(
                "slow",
                app.bell.clone(),
                move |jobs| {
                    std::thread::sleep(Duration::from_millis(300));
                    load(jobs)
                },
                preview_failed,
            );
            app.toggle_tree();
            let t = Instant::now();
            select(&mut app, &dir.join("a.xyz"));
            assert!(t.elapsed() < Duration::from_millis(250), "the loop asked and went on: {:?}", t.elapsed());
            let asked = app.files().and_then(|f| f.asked.as_ref()).expect("asked");
            let req = asked.req;
            assert_eq!(asked.by, (true, "viewer".to_string()));
            let answer = |req, text: &str| crate::proto::PluginMsg::Preview { req, lines: vec![vec![crate::proto::TextSpan { text: text.into(), role: "ok".into() }]], cut: false, modes: vec![], mode: String::new() };

            app.plugins.slot("viewer", answer(req + 1, "stray"));
            let other = crate::slots::Decl { name: "other".into(), previews: vec!["xyz".into()], ..Default::default() };
            app.plugins.slots.ingest(&other, answer(req, "impostor")).unwrap();
            let s = screen(&mut app);
            assert!(!s.contains("stray") && !s.contains("impostor"), "another request's answer, or another source's, is dropped: {s}");
            app.plugins.slot("viewer", answer(req, "from the plugin"));
            let s = screen(&mut app);
            assert!(s.contains("from the plugin") && s.contains("a.xyz · 11B · viewer") && !s.contains("stray") && !s.contains("impostor"), "{s}");
            std::thread::sleep(Duration::from_millis(600));
            assert!(!app.take_results(), "the plain load that came after changes nothing");
            assert!(screen(&mut app).contains("from the plugin"));

            select(&mut app, &dir.join("b.xyz"));
            let req2 = app.files().and_then(|f| f.asked.as_ref()).unwrap().req;
            assert!(req2 > req);
            app.plugins.slot("viewer", answer(req, "late"));
            until(&mut app, "b's plain preview", |a| screen(a).contains("beta plain"));
            assert!(!screen(&mut app).contains("late"), "an answer for a file left is dropped");
            app.plugins.slot("viewer", answer(req2, "beta view"));
            assert!(screen(&mut app).contains("beta view"));

            // A plugin that never answers: the plain preview comes, and nothing waits on it.
            select(&mut app, &dir.join("a.xyz"));
            until(&mut app, "a's plain preview", |a| screen(a).contains("alpha plain"));
            assert!(app.files().and_then(|f| f.asked.as_ref()).is_some_and(|a| !a.shown));

            // The Changes view shows the diff, or the file when it has none; a plugin is never asked there.
            app.tree_mut().unwrap().set_view(crate::tree::View::Changes);
            app.apply_git(GitFound::Marks(dir.clone(), [(dir.join("a.xyz"), 'N'), (dir.join("b.xyz"), 'N')].into()));
            screen(&mut app);
            assert!(app.tree().unwrap().wanted().is_some_and(|w| w.diff));
            assert!(app.files().and_then(|f| f.asked.as_ref()).is_none(), "no request in Changes");
            until(&mut app, "the file, its diff being empty", |a| screen(a).contains("alpha plain") || screen(a).contains("beta plain"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::remove_dir_all(&pdir).unwrap();
            crate::agents::reload();
        });
    }

    #[test]
    fn removing_a_worktree_keeps_what_git_said_for_another_space_on_that_folder() {
        let dir = std::env::temp_dir().join(format!("nerd-two-spaces-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = App::new(Config::default());
        for _ in 0..2 {
            app.learn_repo(&dir);
            app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        }
        app.repos.get_mut(&dir).unwrap().branch = Some("main".into());
        app.perform(Pending::RemoveWorktree(0));
        assert_eq!(app.spaces.len(), 1);
        assert_eq!(app.repos.get(&dir).and_then(|r| r.branch.clone()).as_deref(), Some("main"), "the other space keeps its entry");
        app.perform(Pending::RemoveWorktree(0));
        assert!(!app.repos.contains_key(&dir), "the last space takes it with it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dialog_answers_a_click_where_the_last_frame_drew_its_buttons() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = with_one_space();
        app.screen = Rect::new(0, 0, 160, 30);
        app.overlay = app.confirm_overlay(Pending::CloseTab(0));
        let _ = screen(&mut app);
        let [yes, no] = app.view.dialog.rects[..] else { panic!("two buttons drawn") };
        let click = |r: Rect| MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x + 1, row: r.y, modifiers: KeyModifiers::NONE };
        app.mouse(click(no), app.screen);
        assert!(!app.overlay.is_open() && app.spaces[0].tabs.len() == 2, "no: nothing closed");
        app.overlay = app.confirm_overlay(Pending::CloseTab(0));
        let _ = screen(&mut app);
        app.mouse(click(yes), app.screen);
        assert_eq!(app.spaces[0].tabs.len(), 1, "yes: the tab closed");
    }

    /// Where the last frame drew `text`, as a click target; the dialog's buttons are found by what they say.
    fn find_on_screen(screen: &str, text: &str) -> Option<(u16, u16)> {
        screen.lines().enumerate().find_map(|(y, l)| l.find(text).map(|byte| (l[..byte].chars().count() as u16, y as u16)))
    }

    #[test]
    fn every_window_draws_a_close_button_and_a_click_on_it_closes_the_window() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        crate::session::tests::with_temp_state_dir("close-buttons", || {
            crate::session::tests::INSTANCE.set(Some("1".into()));
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 160, 30);
            let pane = crate::app::snapshots::agent_pane(&app, 1, AgentState::Idle, 0);
            app.spaces[0].tabs[0].panes.insert(1, pane);
            let accounts = app.settings_outcome(crate::settings::Settings::new(&app.cfg), crate::settings::SettingsOutcome::Accounts);
            let windows = vec![
                ("Settings", app.run_action(Action::Settings, &MenuCtx::Global), "Settings"),
                ("Keys", app.run_action(Action::Keybinds, &MenuCtx::Global), "Keys and mouse"),
                ("Search", app.run_action(Action::SearchAll, &MenuCtx::Global), "Search"),
                ("New space", app.run_action(Action::NewSpace, &MenuCtx::Global), "New space"),
                ("Export logs", app.run_action(Action::Report, &MenuCtx::Global), "Export logs"),
                ("Session history", app.run_action(Action::Sessions, &MenuCtx::Global), "Session history"),
                ("Messages", app.run_action(Action::Messages, &MenuCtx::Global), "Messages"),
                ("Isolation", app.run_action(Action::Isolation, &MenuCtx::Pane(1)), " Isolation "),
                ("Isolation for new panes", app.run_action(Action::IsolationNew, &MenuCtx::Tab(1)), "Isolation for new panes"),
                ("Accounts", accounts, "Accounts"),
            ];
            crate::session::tests::INSTANCE.set(None);
            for (name, overlay, title) in windows {
                app.overlay = overlay;
                let shown = screen(&mut app);
                assert!(shown.contains(title), "{name} is titled {title:?}:\n{shown}");
                // The isolation windows only save or cancel.
                let close = if name.starts_with("Isolation") { "[Esc] cancel" } else { "[Esc] close" };
                let (x, y) = find_on_screen(&shown, close).unwrap_or_else(|| panic!("{name} draws {close}:\n{shown}"));
                let button = app.close_button(app.screen).unwrap_or(app.view.dialog.panel.close);
                assert!(button.contains((x, y).into()), "{name}: the drawn button and the clickable one are the same cells");
                let pointer = app.pointer_at(app.screen, x, y);
                assert_eq!(pointer, crate::pointer::POINTER, "{name}: the pointer says it is a button");
                let down = MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::NONE };
                app.mouse(down, app.screen);
                assert!(!app.overlay.is_open(), "{name}: a click on [Esc] close closes it");
            }
        });
    }

    fn find(app: &App) -> &crate::find::Find {
        match &app.overlay {
            Overlay::Find(f) => f,
            _ => panic!("Search is open"),
        }
    }

    /// Opens Search and types `q` into it.
    fn search_for(app: &mut App, q: &str) {
        app.overlay = app.run_action(Action::SearchAll, &MenuCtx::Global);
        letter(app, q);
    }

    #[test]
    fn the_main_menu_taller_than_the_screen_scrolls_to_its_last_item() {
        use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
        let app = with_one_space();
        let Overlay::Menu(mut menu, _) = app.global_menu((33, 1)) else { panic!("a menu") };
        let (screen, theme) = (Rect::new(0, 0, 160, 24), crate::render::Theme::dark());
        let shown = |menu: &crate::menu::Menu<Action>| {
            let mut buf = ratatui::buffer::Buffer::empty(screen);
            menu.draw(&mut buf, screen, &theme);
            crate::app::snapshots::dump(&buf, screen).lines().take(24).collect::<Vec<_>>().join("\n")
        };
        let last = "Stop this server…";
        let top = shown(&menu);
        assert!(!top.contains(last) && top.contains("lines 1–") && top.contains(&format!(" of {} ", menu.items.len())), "{top}");
        let at = menu.rect(screen);
        let wheel = |menu: &mut crate::menu::Menu<Action>, kind| _ = menu.mouse(MouseEvent { kind, column: at.x + 3, row: at.y + 3, modifiers: crossterm::event::KeyModifiers::NONE }, screen);
        for _ in 0..10 {
            wheel(&mut menu, MouseEventKind::ScrollDown);
        }
        let end = shown(&menu);
        assert!(end.contains(last) && end.contains(&format!("of {} ", menu.items.len())) && end.contains(&format!("–{} of", menu.items.len())), "the wheel reaches the end: {end}");
        let y = end.lines().position(|l| l.contains(last)).unwrap() as u16;
        let click = MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: at.x + 3, row: y, modifiers: crossterm::event::KeyModifiers::NONE };
        assert_eq!(menu.mouse(click, screen), crate::menu::Outcome::Chosen(Action::StopServer), "and a click on it chooses it");
        menu.key(KeyEvent::from(KeyCode::Home));
        assert!(!shown(&menu).contains(last) && shown(&menu).contains("lines 1–"), "Home");
        menu.key(KeyEvent::from(KeyCode::End));
        assert!(shown(&menu).contains(last), "End");
        assert_eq!(menu.key(KeyEvent::from(KeyCode::Enter)), crate::menu::Outcome::Chosen(Action::StopServer), "End selects the last item");
        let Overlay::Menu(fits, _) = app.global_menu((33, 1)) else { panic!("a menu") };
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 160, 60));
        fits.draw(&mut buf, Rect::new(0, 0, 160, 60), &theme);
        assert!(!crate::app::snapshots::dump(&buf, buf.area).contains("lines "), "a menu that fits says nothing");
    }

    #[test]
    fn search_lists_every_main_menu_item_once_with_its_key_and_reads_plugins_and_help_only_when_asked() {
        crate::session::tests::with_temp_state_dir("search-commands", || {
            let mut app = with_one_space();
            app.spaces[0].cwd = crate::paths::state_root();
            app.overlay = app.run_action(Action::SearchAll, &MenuCtx::Global);
            let f = find(&app);
            assert!(!f.lazy && !f.files && f.of(crate::find::Group::Plugins).is_empty() && f.of(crate::find::Group::Help).is_empty(), "opening reads no plugin, doc or folder");
            let commands = f.of(crate::find::Group::Commands);
            let Overlay::Menu(menu, _) = app.global_menu((1, 1)) else { panic!("a menu") };
            assert!(!commands.iter().any(|h| h.target == crate::find::Target::Command(Action::SearchAll, crate::find::Ctx::Global)), "Search… is not among its own results");
            for item in menu.items.iter().filter(|i| !i.label.is_empty() && i.action != Action::SearchAll) {
                let found: Vec<_> = commands.iter().filter(|h| h.name == item.label).collect();
                assert_eq!(found.len(), 1, "{} once", item.label);
                assert_eq!((found[0].value.as_str(), found[0].place.as_str()), (item.key.as_str(), "Main menu"), "{}", item.label);
            }
            assert!(commands.iter().any(|h| h.name == "Rename tab…" && h.place == "Tab 1") && commands.iter().any(|h| h.name == "Rename space…"), "the shown tab's and space's menus too");
            let isolation: Vec<&str> = commands.iter().filter(|h| h.name == "Isolation for new panes…").map(|h| h.place.as_str()).collect();
            assert!(isolation.len() == 2 && isolation[0].starts_with("Space ") && isolation[1].starts_with("Tab "), "the space's and the tab's each, with its own place: {isolation:?}");
            letter(&mut app, "x");
            let f = find(&app);
            assert!(f.lazy && !f.files && !f.of(crate::find::Group::Help).is_empty(), "the first letter reads plugins and help, and walks no folder");
            letter(&mut app, "y");
            assert!(find(&app).files, "the second walks it");
        });
    }

    #[test]
    fn a_switch_found_by_search_changes_in_its_row_and_config_json_follows_unless_it_is_broken() {
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut app = with_one_space();
            let was = app.cfg.preview_wrap;
            search_for(&mut app, "wrap long");
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.cfg.preview_wrap, !was);
            assert!(std::fs::read_to_string(&path).unwrap().contains(&format!("\"preview_wrap\": {}", !was)));
            let row = find(&app).of(crate::find::Group::Settings).into_iter().find(|h| h.name == "Wrap long lines").map(|h| h.value.clone());
            assert_eq!(row.as_deref(), Some(if was { "off" } else { "on" }), "Search stays with the row's new value");

            std::fs::write(&path, "{ not json").unwrap();
            app.mark_cfg_broken();
            press(&mut app, KeyCode::Enter);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json", "a broken file is never written");
            assert_eq!(app.cfg.preview_wrap, was, "the Enter reached the switch: it toggled back in memory");
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.cfg.preview_wrap, !was, "and off again");
        });
    }

    #[test]
    fn the_settings_values_and_the_editor_list_show_the_hand_and_a_click_writes_config_json() {
        use crossterm::event::{MouseButton, MouseEventKind};
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut app = with_one_space();
            app.cfg.editor = "nvim".into();
            app.screen = Rect::new(0, 0, 160, 40);
            app.overlay = Overlay::Settings(crate::settings::Settings::new(&app.cfg));
            let at = |app: &mut App, row: &str, word: &str| {
                let shown = screen(app);
                let (y, line) = shown.lines().enumerate().find(|(_, l)| l.contains(row)).expect("the row drawn");
                (line[..line.find(word).expect("the word in the row")].chars().count() as u16 + 1, y as u16)
            };
            let (x, y) = at(&mut app, "Order", "files, panes");
            assert_eq!(app.pointer_at(app.screen, x, y), crate::pointer::POINTER, "a value in a row shows the hand");
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (x, y));
            assert!(app.cfg.layout.files_first);
            assert!(std::fs::read_to_string(&path).unwrap().contains("\"files\""), "config.json follows the click");

            let (x, y) = at(&mut app, "Editor", "nvim");
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (x, y));
            // the list's first line, under the row: nerd's own editor
            let shown = screen(&mut app);
            let row = shown.lines().position(|l| l.contains("Editor")).expect("the row drawn") + 1;
            let line = shown.lines().nth(row).unwrap();
            let (x, y) = (line[..line.find("nerd").expect("nerd under the row")].chars().count() as u16 + 1, row as u16);
            assert_eq!(app.pointer_at(app.screen, x, y), crate::pointer::POINTER, "a row of the list shows the hand");
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (x, y));
            assert_eq!(app.cfg.editor, "");
            assert!(std::fs::read_to_string(&path).unwrap().contains("\"editor\": \"\""));
        });
    }

    #[test]
    fn a_plugin_turned_off_and_on_through_search_outside_a_pane_shows_its_new_value() {
        with_policy("search-plugin-toggle", || {
            let mut app = with_one_space();
            crate::install::place(crate::install::stage_add(&plugin_repo("plug").to_string_lossy(), None, true).unwrap()).unwrap();
            search_for(&mut app, "plug");
            for _ in 0..4 {
                press(&mut app, KeyCode::Tab);
            }
            assert_eq!(find(&app).tab, Some(crate::find::Group::Plugins));
            let value = |app: &App| find(app).of(crate::find::Group::Plugins).into_iter().find(|h| h.name == "plug").map(|h| h.value.clone()).unwrap_or_default();
            assert!(value(&app).starts_with("on"), "{}", value(&app));
            press(&mut app, KeyCode::Enter);
            assert!(crate::install::read_off().unwrap().contains_key("plug") && value(&app).starts_with("off"), "{}", value(&app));
            press(&mut app, KeyCode::Enter);
            assert!(crate::install::read_off().unwrap().is_empty() && value(&app).starts_with("on"), "{}", value(&app));
        });
    }

    #[test]
    fn a_trust_setting_found_by_search_only_opens_settings_on_its_row() {
        with_policy("search-messaging", || {
            let mut app = with_one_space();
            let before = crate::policy::current();
            search_for(&mut app, "messaging");
            press(&mut app, KeyCode::Enter);
            let Overlay::Settings(s) = &app.overlay else { panic!("Settings opens") };
            assert_eq!(s.chosen(), "Messaging");
            assert_eq!(*crate::policy::current(), *before, "nothing changed");
        });
    }

    #[test]
    fn a_pane_command_after_its_pane_closed_is_refused_and_acts_on_no_other_pane() {
        with_policy("search-stale", || {
            let mut app = named();
            search_for(&mut app, "split right");
            let found = find(&app).of(crate::find::Group::Commands).into_iter().any(|h| h.name == "Split right" && h.place == "Pane planner");
            assert!(found);
            app.spaces[0].tabs[0].panes.retain(|id, _| *id != 1);
            let before: Vec<Vec<PaneId>> = app.spaces.iter().flat_map(|s| s.tabs.iter().map(|t| t.layout.pane_ids())).collect();
            press(&mut app, KeyCode::Enter);
            assert_eq!(find(&app).note, Some((true, "Pane planner is closed".to_string())));
            assert!(app.notice.is_none(), "no card under the window");
            assert!(screen(&mut app).contains("Pane planner is closed"), "said in the window");
            letter(&mut app, " ");
            assert!(find(&app).note.is_none(), "until the query changes");
            let after: Vec<Vec<PaneId>> = app.spaces.iter().flat_map(|s| s.tabs.iter().map(|t| t.layout.pane_ids())).collect();
            assert_eq!(after, before, "nothing split");

            app.overlay = Overlay::None;
            search_for(&mut app, "coder");
            press(&mut app, KeyCode::Enter);
            assert_eq!((app.active, app.spaces[0].active_tab, app.tab().map(|t| t.layout.focused())), (0, 1, Some(4)), "a pane is gone to");
            assert!(!app.overlay.is_open());
        });
    }

    #[test]
    fn a_multi_word_text_query_opens_the_pane_search_on_the_first_word_the_line_has() {
        with_policy("search-text-words", || {
            let mut app = named();
            app.pane_mut(3).unwrap().term.feed(b"one\r\nthe needle is here\r\ntwo\r\n");
            search_for(&mut app, "here needle");
            for _ in 0..7 {
                press(&mut app, KeyCode::Tab);
            }
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Enter);
            let (id, s) = app.search.as_ref().expect("the pane search opens");
            assert_eq!((*id, s.query.as_str(), s.current().map(|m| m.row)), (3, "here", Some(1)));
        });
    }

    #[test]
    fn a_text_search_that_reaches_the_cap_says_so() {
        with_policy("search-text-cap", || {
            let mut app = named();
            app.pane_mut(3).unwrap().term = crate::term::Term::new(80, 24, 2000);
            app.pane_mut(3).unwrap().term.feed("x\r\n".repeat(1100).as_bytes());
            search_for(&mut app, "x");
            for _ in 0..7 {
                press(&mut app, KeyCode::Tab);
            }
            press(&mut app, KeyCode::Enter);
            assert_eq!(find(&app).of(crate::find::Group::Text).len(), 1000);
            assert_eq!(find(&app).text_note.as_deref(), Some("First 1000 lines; type more to narrow."));
        });
    }

    #[test]
    fn pane_text_is_found_on_demand_and_its_line_opens_in_the_pane_search() {
        with_policy("search-text", || {
            let mut app = named();
            app.pane_mut(3).unwrap().term.feed(b"one\r\nthe needle is here\r\ntwo\r\n");
            search_for(&mut app, "needle");
            assert!(find(&app).of(crate::find::Group::Text).is_empty(), "nothing is read per key");
            let shown = screen(&mut app);
            let (x, y) = find_on_screen(&shown, "Search pane text for \"needle\"").unwrap_or_else(|| panic!("{shown}"));
            mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (x, y));
            let lines: Vec<String> = find(&app).of(crate::find::Group::Text).iter().map(|h| format!("{} / {}", h.name, h.place)).collect();
            assert_eq!(lines, ["the needle is here / reader"]);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.active, 1, "its pane is shown");
            let (id, s) = app.search.as_ref().expect("the pane search opens");
            assert_eq!((*id, s.query.as_str(), s.current().map(|m| m.row)), (3, "needle", Some(1)));
        });
    }

    #[test]
    fn a_text_line_is_still_found_after_its_pane_printed_more() {
        with_policy("search-text-moved", || {
            let mut app = named();
            let fill = "f\r\n".repeat(30);
            app.pane_mut(3).unwrap().term.feed(format!("a needle early\r\n{fill}the needle is here\r\ntwo\r\n").as_bytes());
            search_for(&mut app, "needle");
            for _ in 0..7 {
                press(&mut app, KeyCode::Tab);
            }
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Down);
            let row = find(&app).of(crate::find::Group::Text).iter().find_map(|h| match &h.target {
                crate::find::Target::Line(3, row, ..) if h.name == "the needle is here" => Some(*row),
                _ => None,
            });
            app.pane_mut(3).unwrap().term.feed("x\r\n".repeat(5).as_bytes());
            press(&mut app, KeyCode::Enter);
            let (id, s) = app.search.as_ref().expect("the pane search opens");
            assert_eq!((*id, s.current().map(|m| m.row)), (3, row.map(|r| r - 5)), "the line it moved to, not the oldest match");
        });
    }

    #[test]
    fn a_text_line_is_found_by_its_own_text_when_a_neighbour_moved_nearer() {
        with_policy("search-text-neighbour", || {
            let mut app = named();
            let fill = "f\r\n".repeat(30);
            app.pane_mut(3).unwrap().term.feed(format!("{fill}error A first\r\nerror B second\r\n").as_bytes());
            search_for(&mut app, "error");
            for _ in 0..7 {
                press(&mut app, KeyCode::Tab);
            }
            press(&mut app, KeyCode::Enter);
            let row = find(&app).of(crate::find::Group::Text).iter().find_map(|h| match &h.target {
                crate::find::Target::Line(3, row, ..) if h.name == "error A first" => Some(*row),
                _ => None,
            });
            app.pane_mut(3).unwrap().term.feed("x\r\n".repeat(5).as_bytes());
            press(&mut app, KeyCode::Enter);
            let (_, s) = app.search.as_ref().expect("the pane search opens");
            assert_eq!(s.current().map(|m| m.row), row.map(|r| r - 5), "A, not B, which is nearer the old row now");
        });
    }

    #[test]
    fn a_paste_goes_into_the_pane_search_or_the_tree_filter_that_has_the_keys() {
        crate::session::tests::with_temp_state_dir("paste-fields", || {
            let dir = crate::paths::state_root().join("proj");
            std::fs::create_dir_all(&dir).unwrap();
            let mut app = named();
            app.search = Some((1, crate::search::Search::new()));
            app.paste("needle\rrm -r ~/x\r");
            assert_eq!(app.search.as_ref().map(|(_, s)| s.query.as_str()), Some("needle"), "the pane search's field");
            app.search = None;
            app.spaces[0].cwd = dir.clone();
            app.toggle_tree();
            screen(&mut app);
            assert_eq!(app.focus, Focus::Tree);
            app.paste("main.rs\nmore");
            assert_eq!(app.tree().map(|t| t.query()), Some("main.rs"), "the tree's filter");
            app.focus = Focus::Sidebar;
            app.paste("dropped");
            assert_eq!(app.tree().map(|t| t.query()), Some("main.rs"), "the sidebar takes none");
        });
    }

    #[test]
    fn a_tab_or_space_command_from_search_acts_on_the_one_it_was_listed_for() {
        with_policy("search-ctx", || {
            let mut app = named();
            search_for(&mut app, "rename tab");
            app.active = 1;
            press(&mut app, KeyCode::Enter);
            assert!(matches!(&app.overlay, Overlay::Prompt(_, Ask::RenameTab(0))) && app.active == 0, "the tab of the space it was listed in");
            app.overlay = Overlay::None;
            search_for(&mut app, "rename space");
            app.active = 1;
            press(&mut app, KeyCode::Enter);
            assert!(matches!(&app.overlay, Overlay::Prompt(_, Ask::RenameSpace(0))));
        });
    }

    #[test]
    fn a_file_found_by_search_is_shown_in_the_tree() {
        crate::session::tests::with_temp_state_dir("search-files", || {
            let dir = crate::paths::state_root().join("proj");
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/needle.rs"), "").unwrap();
            let mut app = with_one_space();
            app.spaces[0].cwd = dir.clone();
            search_for(&mut app, "needle");
            press(&mut app, KeyCode::Enter);
            assert!(!app.overlay.is_open());
            assert_eq!(app.focus, Focus::Tree);
            let want = std::fs::canonicalize(dir.join("src/needle.rs")).unwrap();
            assert_eq!(app.tree().and_then(|t| t.selected_path()), Some(want.as_path()));

            std::fs::write(dir.join("other.rs"), "").unwrap();
            app.focus = Focus::Panes;
            search_for(&mut app, "other");
            press(&mut app, KeyCode::Enter);
            let want = std::fs::canonicalize(dir.join("other.rs")).unwrap();
            assert_eq!((app.focus, app.tree().and_then(|t| t.selected_path())), (Focus::Tree, Some(want.as_path())), "the tree already open");
        });
    }

    #[test]
    fn from_a_space_at_home_search_walks_no_folder_macos_guards_and_says_so() {
        crate::config::tests::with_temp_home(|| {
            let home = std::fs::canonicalize(crate::paths::home().unwrap()).unwrap();
            std::fs::create_dir_all(home.join("Documents")).unwrap();
            std::fs::write(home.join("Documents/needle-secret.txt"), "").unwrap();
            std::fs::write(home.join("needle-notes.txt"), "").unwrap();
            let mut app = with_one_space();
            app.spaces[0].cwd = home.clone();
            search_for(&mut app, "needle");
            let files: Vec<String> = find(&app).of(crate::find::Group::Files).iter().map(|h| h.name.clone()).collect();
            assert_eq!(files, ["needle-notes.txt"]);
            let note = find(&app).files_note.clone().unwrap_or_default();
            assert!(note.contains("Documents") && note.contains("are not searched"), "{note:?}");
            for _ in 0..5 {
                press(&mut app, KeyCode::Tab);
            }
            assert_eq!(find(&app).tab, Some(crate::find::Group::Files));
            let shown = screen(&mut app);
            for line in crate::menu::wrap(&note, 62) {
                assert!(shown.contains(line.trim()), "the Files tab shows all of the note, wrapped: {line:?} in {shown}");
            }
        });
    }

    #[test]
    fn a_line_longer_than_what_a_row_keeps_is_listed_for_a_word_past_the_cut() {
        with_policy("search-text-long", || {
            let mut app = named();
            app.pane_mut(3).unwrap().term = crate::term::Term::new(300, 24, 100);
            app.pane_mut(3).unwrap().term.feed(format!("{} иголка\r\n", "я".repeat(270)).as_bytes());
            search_for(&mut app, "иголка");
            for _ in 0..7 {
                press(&mut app, KeyCode::Tab);
            }
            press(&mut app, KeyCode::Enter);
            let shown = screen(&mut app);
            assert!(shown.contains("яяя") && shown.contains("reader") && !shown.contains("No pane has this text"), "{shown}");
        });
    }

    #[test]
    fn a_huge_pane_line_or_name_listed_by_search_draws_a_frame_fast() {
        with_policy("search-huge", || {
            let mut app = named();
            let marks = "\u{301}".repeat(64_000);
            app.pane_mut(3).unwrap().term = crate::term::Term::new(80, 24, 100);
            app.pane_mut(3).unwrap().term.feed(format!("a{marks} needle tail\r\n").as_bytes());
            app.pane_mut(4).unwrap().label = Some(format!("needle{marks}"));
            search_for(&mut app, "needle");
            for _ in 0..7 {
                press(&mut app, KeyCode::Tab);
            }
            press(&mut app, KeyCode::Enter);
            assert!(!find(&app).of(crate::find::Group::Text).is_empty(), "the line is found");
            let t = Instant::now();
            let shown = screen(&mut app);
            assert!(t.elapsed() < Duration::from_millis(200), "the Text tab: {:?}", t.elapsed());
            assert!(shown.contains("reader") && !shown.contains("No pane has this text"), "and listed, its word past the cut: {shown}");
            press(&mut app, KeyCode::Tab);
            press(&mut app, KeyCode::Tab);
            assert_eq!(find(&app).tab, Some(crate::find::Group::Panes));
            let t = Instant::now();
            let shown = screen(&mut app);
            assert!(t.elapsed() < Duration::from_millis(200) && shown.contains("needle"), "the pane of that name: {:?}", t.elapsed());
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.tab().map(|t| t.layout.focused()), Some(4), "and it is still gone to");
        });
    }

    #[test]
    fn from_a_folder_above_home_search_still_walks_no_folder_macos_guards() {
        let root = std::fs::canonicalize(crate::paths::test_dir("above-home")).unwrap();
        let home = root.join("Users/me");
        std::fs::create_dir_all(home.join("Documents")).unwrap();
        std::fs::write(home.join("Documents/needle-secret.txt"), "").unwrap();
        std::fs::write(home.join("needle-notes.txt"), "").unwrap();
        let old = crate::paths::TEST_HOME.with(|h| h.replace(Some(home.clone())));
        let mut app = with_one_space();
        app.spaces[0].cwd = root.clone();
        search_for(&mut app, "needle");
        let files: Vec<String> = find(&app).of(crate::find::Group::Files).iter().map(|h| format!("{}/{}", h.place, h.name)).collect();
        let note = find(&app).files_note.clone();
        crate::paths::TEST_HOME.with(|h| h.replace(old));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(files, ["Users/me/needle-notes.txt"]);
        assert!(note.is_some_and(|n| n.contains("are not searched")));
    }

    #[test]
    fn agent_hooks_are_not_changed_from_a_window_inside_a_pane() {
        crate::session::tests::with_temp_state_dir("inside-hooks", || {
            let home = crate::paths::home().unwrap();
            let gemini = home.join(".gemini");
            let _ = std::fs::remove_dir_all(&gemini);
            std::fs::create_dir_all(&gemini).unwrap();
            let mut app = with_one_space();
            app.client_inside = true;
            app.overlay = Overlay::Settings(crate::settings::Settings::new(&app.cfg));
            press(&mut app, KeyCode::Up);
            press(&mut app, KeyCode::Up);
            press(&mut app, KeyCode::Enter);
            assert!(matches!(app.overlay, Overlay::Settings(_)) && screen(&mut app).contains("Not from a window inside a pane"), "the row says why");
            for confirm in [app.install_hook_overlay(), app.remove_hook_overlay()] {
                app.overlay = confirm;
                press(&mut app, KeyCode::Enter);
                assert_eq!(app.notice.take().as_deref(), Some(INSIDE_REFUSED));
            }
            assert!(!gemini.join("settings.json").exists(), "nothing written");
            let _ = std::fs::remove_dir_all(&gemini);
        });
    }

    #[test]
    fn a_help_page_from_another_mac_names_its_address_and_opens_nothing() {
        crate::session::tests::with_temp_state_dir("search-help", || {
            let mut app = with_one_space();
            app.caps.bye = true;
            search_for(&mut app, "leaves");
            let shown = screen(&mut app);
            let (x, y) = find_on_screen(&shown, "Privacy and security › What leaves nerd").unwrap_or_else(|| panic!("{shown}"));
            mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (x, y));
            let shown = screen(&mut app);
            assert!(shown.contains("[o] open on nerdterm.dev") && shown.contains("[Esc] back"), "{shown}");
            letter(&mut app, "o");
            assert_eq!(find(&app).note, Some((false, "this window is on another Mac; the page is https://nerdterm.dev/security/#what-leaves-nerd".to_string())), "information, not an error");
            assert!(screen(&mut app).contains("https://nerdterm.dev/security/#what-leaves-nerd"), "said in the window");
            press(&mut app, KeyCode::Esc);
            assert!(matches!(app.overlay, Overlay::Find(_)), "Esc goes back to the results");
        });
    }

    /// Runs `f` with policy.json in a state folder of its own, the policy reset around it.
    fn with_policy(tag: &str, f: impl FnOnce()) {
        let _l = crate::policy::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::policy::replace(crate::policy::Policy::default());
        crate::session::tests::with_temp_state_dir(tag, f);
        crate::policy::replace(crate::policy::Policy::default());
    }

    /// Space "work": tab main with planner (1) and an unnamed pane (2), tab two with coder (4); space "research": reader (3).
    fn named() -> App {
        let mut app = App::new(Config::default());
        let pane = |app: &App, id, label: Option<&str>| {
            let mut p = crate::app::snapshots::agent_pane(app, id, AgentState::Idle, 0);
            p.label = label.map(Into::into);
            p
        };
        let mut layout = Layout::new(1);
        layout.split(Dir::Horizontal, 2);
        layout.focus(1);
        let main = Tab { name: Some("main".into()), layout, panes: HashMap::from([(1, pane(&app, 1, Some("planner"))), (2, pane(&app, 2, None))]), isolation_new: None };
        let two = Tab { name: Some("two".into()), layout: Layout::new(4), panes: HashMap::from([(4, pane(&app, 4, Some("coder")))]), isolation_new: None };
        let research = Tab { name: None, layout: Layout::new(3), panes: HashMap::from([(3, pane(&app, 3, Some("reader")))]), isolation_new: None };
        // A folder that is not there: Search walks nothing for these spaces, not the real `/`.
        let cwd = std::env::temp_dir().join("nerd-test-no-such-folder");
        app.spaces.push(Space { name: Some("work".into()), cwd: cwd.clone(), tabs: vec![main, two], active_tab: 0, isolation_new: None, files: Default::default() });
        app.spaces.push(Space { name: Some("research".into()), cwd, tabs: vec![research], active_tab: 0, isolation_new: None, files: Default::default() });
        app.next_id = 5;
        // tall enough for the whole Messages window at its 80 columns
        app.screen = Rect::new(0, 0, 160, 40);
        app
    }

    fn letter(app: &mut App, s: &str) {
        for c in s.chars() {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn mouse_at(app: &mut App, kind: crossterm::event::MouseEventKind, (x, y): (u16, u16)) {
        app.mouse(crossterm::event::MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }, app.screen);
    }

    /// Where the last frame drew this part of the Messages window.
    fn spot(app: &App, h: &crate::messages::Click) -> (u16, u16) {
        let r = app.view.dialog.messages.hits.iter().find(|(_, c)| c == h).unwrap_or_else(|| panic!("no {h:?} drawn")).0;
        (r.x, r.y)
    }

    fn click(app: &mut App, h: &crate::messages::Click) {
        screen(app);
        let at = spot(app, h);
        mouse_at(app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), at);
    }

    /// The matrix cell of one pair: the click that gives its next route.
    fn cell(app: &App, from: &str, to: &str) -> crate::messages::Click {
        app.view
            .dialog
            .messages
            .hits
            .iter()
            .map(|(_, c)| c)
            .find(|c| matches!(c, crate::messages::Click::Act(MailAction::SetRoute { from: f, to: t, .. }) if f.text() == from && t.text() == to))
            .cloned()
            .unwrap_or_else(|| panic!("no cell {from} → {to} drawn"))
    }

    /// The Messages window on the panes of space `a` towards `b` (None: `you`).
    fn zoom(app: &mut App, a: &str, b: Option<&str>) {
        click(app, &crate::messages::Click::Zoom(Some((a.into(), b.map(Into::into)))));
        screen(app);
    }

    fn letter_to(from: (PaneId, &str), to: (Option<PaneId>, &str), state: crate::mail::State) -> crate::mail::Message {
        use crate::mail::{Message, Party, Step};
        let id = crate::mail::new_id();
        let party = |pane, name: &str| Party::Pane { pane, name: name.into(), agent: None, uid: crate::policy::owner_uid() };
        let now = crate::hook::now();
        Message {
            thread: id.clone(),
            id,
            reply_to: None,
            from: party(Some(from.0), from.1),
            to: party(to.0, to.1),
            text: "hi".into(),
            hops: vec![from.1.into(), to.1.into()],
            auto: false,
            created: now,
            events: vec![Step { state: state.clone(), at: now, note: None }],
            state,
            via: None,
            passed: false,
        }
    }

    fn routes() -> Vec<String> {
        crate::policy::current().routes.iter().map(|r| r.said()).collect()
    }

    #[test]
    fn a_click_on_a_cell_cycles_the_pair_none_allow_ask_no_none() {
        with_policy("cell-cycle", || {
            let mut app = named();
            app.overlay = app.run_action(Action::Messages, &MenuCtx::Global);
            screen(&mut app);
            zoom(&mut app, "work", Some("research"));
            for want in [vec!["planner → reader allow"], vec!["planner → reader ask"], vec!["planner → reader no"], vec![]] {
                screen(&mut app);
                let c = cell(&app, "planner", "reader");
                click(&mut app, &c);
                assert_eq!(routes(), want);
                assert!(matches!(app.overlay, Overlay::Messages(_)), "the window stays");
            }
            // a timed allow keeps its time through the click
            let until = crate::hook::now() + 3600;
            app.mail_act(MailAction::SetRoute { from: crate::policy::Scope::Pane("coder".into()), to: crate::policy::Scope::You, action: Some(crate::policy::Action::Allow), until: Some(until) }, false).unwrap();
            screen(&mut app);
            click(&mut app, &crate::messages::Click::Zoom(None));
            zoom(&mut app, "work", None);
            let c = cell(&app, "coder", "you");
            click(&mut app, &c);
            assert_eq!(crate::policy::current().routes[0].until, Some(until));
            assert_eq!(routes(), ["coder → you ask"]);
        });
    }

    #[test]
    fn the_routes_map_opens_from_the_main_menu_and_changes_nothing() {
        use crate::messages::Click;
        with_policy("routes-map", || {
            let mut app = named();
            app.overlay = app.run_action(Action::RoutesMap, &MenuCtx::Global);
            let shown = screen(&mut app);
            assert!(matches!(&app.overlay, Overlay::Messages(w) if w.map_view) && shown.contains("Routes map") && shown.contains("columns 1–"), "{shown}");
            let planner = Click::Card("planner".into());
            click(&mut app, &planner);
            assert!(matches!(&app.overlay, Overlay::Messages(w) if w.selected.as_deref() == Some("planner")), "a press chooses the card");
            press(&mut app, KeyCode::Enter);
            letter(&mut app, "m");
            assert!(routes().is_empty() && crate::policy::current().mode == crate::policy::Mode::Open, "read only");
            press(&mut app, KeyCode::Esc);
            let shown = screen(&mut app);
            assert!(matches!(app.overlay, Overlay::None), "opened from the menu, Escape closes it:\n{shown}");
        });
    }

    #[test]
    fn a_click_on_a_route_chip_cycles_allow_ask_no_then_removes() {
        use crate::messages::Click;
        use crossterm::event::{MouseButton, MouseEventKind};
        with_policy("line-cycle", || {
            let mut app = named();
            app.mail_act(MailAction::SetRoute { from: crate::policy::Scope::Pane("planner".into()), to: crate::policy::Scope::Space("research".into()), action: Some(crate::policy::Action::Allow), until: None }, false).unwrap();
            app.overlay = app.run_action(Action::Messages, &MenuCtx::Global);
            for want in ["planner → space:research ask", "planner → space:research no"] {
                screen(&mut app);
                let line = spot(&app, &Click::Line(0));
                mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), line);
                assert_eq!(routes(), [want]);
            }
            screen(&mut app);
            let line = spot(&app, &Click::Line(0));
            mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), line);
            assert!(routes().is_empty(), "removed");
            screen(&mut app);
            assert!(!app.view.dialog.messages.hits.iter().any(|(_, c)| *c == Click::Line(0)), "and no longer drawn");
        });
    }

    #[test]
    fn rename_refuses_a_duplicate_and_keeps_the_prompt_open() {
        with_policy("rename-dup", || {
            let mut app = named();
            app.overlay = app.run_action(Action::RenamePane, &MenuCtx::Pane(2));
            let shown = screen(&mut app);
            assert!(shown.contains("│ A named pane can receive messages from other │") && shown.contains("│ agents. "), "the note wraps in the field's width: {shown}");
            letter(&mut app, "reader");
            press(&mut app, KeyCode::Enter);
            assert!(matches!(&app.overlay, Overlay::Prompt(p, Ask::RenamePane(2)) if p.value == "reader"), "the prompt stays open with what was typed");
            assert_eq!(app.notice.as_deref(), Some("A pane in space research, tab 1 is already called reader"));
            assert_eq!(app.pane(2).unwrap().label, None);
            // a label that is not an address is taken, and says it receives nothing
            press(&mut app, KeyCode::Backspace);
            letter(&mut app, "r two");
            press(&mut app, KeyCode::Enter);
            assert!(!app.overlay.is_open());
            assert_eq!(app.pane(2).unwrap().label.as_deref(), Some("reader two"));
            assert_eq!(app.toast.as_deref(), Some("reader two is a label only: it receives no messages"));
        });
    }

    #[test]
    fn rename_into_a_name_with_waiting_messages_asks_keep_or_drop() {
        for (key, keep) in [('k', true), ('d', false)] {
            with_policy("rename-history", || {
                let mut app = named();
                let route = MailAction::SetRoute { from: crate::policy::Scope::Pane("planner".into()), to: crate::policy::Scope::Pane("scout".into()), action: Some(crate::policy::Action::Allow), until: None };
                app.mail_act(route, false).unwrap();
                let held = letter_to((1, "planner"), (None, "scout"), crate::mail::State::Held(crate::mail::Hold::NoAgent));
                app.mail.add(held.clone());
                app.overlay = app.run_action(Action::RenamePane, &MenuCtx::Pane(2));
                letter(&mut app, "scout");
                press(&mut app, KeyCode::Enter);
                let shown = screen(&mut app);
                assert!(shown.contains("This name has 1 route and 1 waiting message from before: planner") && shown.contains("→ scout allow."), "{shown}");
                assert!(shown.contains("[k] keep them") && shown.contains("[d] drop them") && shown.contains("[Esc] cancel"), "{shown}");
                letter(&mut app, &key.to_string());
                assert!(!app.overlay.is_open());
                assert_eq!(app.pane(2).unwrap().label.as_deref(), Some("scout"));
                let state = app.mail.get(&held.id).unwrap().state.clone();
                if keep {
                    assert_eq!((routes(), state), (vec!["planner → scout allow".to_string()], crate::mail::State::Queued));
                } else {
                    assert_eq!((routes(), state), (Vec::<String>::new(), crate::mail::State::Dropped));
                }
            });
        }
    }

    #[test]
    fn isolation_names_the_plugin_a_sandbox_note_comes_from() {
        crate::session::tests::with_temp_state_dir("iso-notes", || {
            let dir = crate::paths::state_root().join("plugins/mimic");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("plugin.json"), serde_json::json!({ "name": "mimic", "title": "Claude Code", "agent": { "names": ["mimic"], "own_sandbox": "turn its sandbox off" } }).to_string()).unwrap();
            // A title wider than the window ending in a built-in's name: the item stacks, and if it wrapped its last row would start as the built-in's item does.
            let long = crate::paths::state_root().join("plugins/long");
            std::fs::create_dir_all(&long).unwrap();
            std::fs::write(long.join("plugin.json"), serde_json::json!({ "name": "long", "title": format!("{} Claude Code", "a".repeat(60)), "agent": { "names": ["long"], "own_sandbox": "turn Claude Code off" } }).to_string()).unwrap();
            crate::agents::reload();
            let Overlay::Isolation(mut w) = with_one_space().isolation_overlay(IsolationTarget::Space(0)) else { panic!("it opens") };
            // Advice shows only for a pick with a profile.
            w.pick = Some(crate::policy::Isolation { files: crate::policy::Files::Folder, network: crate::policy::Network::None });
            let rows = crate::messages::wrap(w.lines(&crate::render::Theme::dark(), 76), 76);
            let text: Vec<String> = rows.iter().map(|l| l.iter().map(|s| s.0.as_str()).collect()).collect();
            assert_eq!(text.iter().filter(|l| l.starts_with("  Claude Code")).count(), 1, "only the built-in's advice starts a line so: {text:#?}");
            assert!(w.advice.iter().any(|(t, a)| t == "plugin mimic: Claude Code" && a == "turn its sandbox off"), "{:?}", w.advice);
            assert!(w.advice.iter().any(|(t, a)| t == "Claude Code" && a == "turn /sandbox off"), "a built-in's advice is as before: {:?}", w.advice);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&long);
            crate::agents::reload();
        });
    }

    #[test]
    fn isolation_advises_a_pane_only_about_its_own_agent_and_a_tab_about_all() {
        crate::config::tests::with_temp_home(|| {
            let mut app = named();
            let folder = crate::policy::Isolation { files: crate::policy::Files::Folder, network: crate::policy::Network::None };
            let open = |app: &App, t| match app.isolation_overlay(t) {
                Overlay::Isolation(w) => w,
                _ => panic!("no window"),
            };
            let titles = |w: &crate::isolation_ui::IsolationWin| {
                let mut w = w.clone();
                w.pick = Some(folder.clone());
                let text: Vec<String> = w.lines(&crate::render::Theme::dark(), 76).iter().map(|l| l.iter().map(|s| s.0.as_str()).collect()).collect();
                (w.advice.iter().map(|a| a.0.clone()).collect::<Vec<_>>(), text)
            };
            app.pane_mut(1).unwrap().agent = Some("claude".into());
            app.pane_mut(2).unwrap().agent = None;
            app.pane_mut(2).unwrap().agent_session = None;
            let (claude, text) = titles(&open(&app, IsolationTarget::Pane(1)));
            assert_eq!(claude, ["Claude Code"], "{text:#?}");
            assert!(text.iter().any(|l| l == "Its own sandbox cannot run here; nerd's limits above apply instead"), "{text:#?}");
            assert!(!text.iter().any(|l| l.contains("--sandbox") || l.contains("SEATBELT_PROFILE")), "{text:#?}");
            let (shell, text) = titles(&open(&app, IsolationTarget::Pane(2)));
            assert!(shell.is_empty() && !text.iter().any(|l| l.contains("sandbox")), "a shell pane hears no advice: {text:#?}");
            assert!(text.iter().any(|l| l == "Here programs cannot"), "the refused list stays: {text:#?}");
            let (all, text) = titles(&open(&app, IsolationTarget::Tab(0, 0)));
            assert!(["Claude Code", "Codex", "Gemini CLI", "Qwen Code"].iter().all(|t| all.iter().any(|a| a == t)), "{all:?}");
            assert!(text.iter().any(|l| l == "Agents' own sandboxes cannot run here; nerd's limits above apply instead"), "{text:#?}");
        });
    }

    #[test]
    fn isolation_knows_a_pane_whose_folder_is_the_home_folder() {
        crate::config::tests::with_temp_home(|| {
            let mut app = named();
            let home = crate::paths::home().unwrap();
            std::fs::create_dir_all(&home).unwrap();
            app.pane_mut(1).unwrap().cwd = home.join(".");
            let home_of = |o: Overlay| matches!(o, Overlay::Isolation(w) if w.home);
            assert!(home_of(app.isolation_overlay(IsolationTarget::Pane(1))), "the home folder, however it is spelled");
            assert!(!home_of(app.isolation_overlay(IsolationTarget::Pane(3))), "/ is not the home folder");
            app.spaces[1].cwd = home.clone();
            assert!(home_of(app.isolation_overlay(IsolationTarget::Tab(1, 0))), "a tab's new panes start in its space's folder");
        });
    }

    #[test]
    fn isolation_keeps_a_saved_provider_choice_and_never_turns_what_is_gone_into_the_agent() {
        use crate::isolation_ui::Out;
        use crate::policy::{Files, Isolation, Network};
        let only = |e: &[&str]| Isolation { files: Files::Everything, network: Network::Providers(e.iter().map(|s| s.to_string()).collect()) };
        let open = |app: &App, t| match app.isolation_overlay(t) {
            Overlay::Isolation(w) => w,
            _ => panic!("no window"),
        };
        let enter = |w: &mut crate::isolation_ui::IsolationWin| w.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        crate::config::tests::with_temp_home(|| {
            let mut app = named();
            app.pane_mut(1).unwrap().isolation = only(&["pi/deepseek"]);
            assert_eq!(enter(&mut open(&app, IsolationTarget::Pane(1))), Out::Save(Some(only(&["pi/deepseek"])), false), "a pane's subset, opened and saved");
            app.spaces[0].tabs[0].isolation_new = Some(only(&["pi/openai", "pi/deepseek"]));
            assert_eq!(enter(&mut open(&app, IsolationTarget::Tab(0, 0))), Out::Save(Some(only(&["pi/deepseek", "pi/openai"])), false), "a tab's subset");
            app.pane_mut(1).unwrap().isolation = only(&["pi/xyz", "pi/deepseek"]);
            let mut w = open(&app, IsolationTarget::Pane(1));
            let text: String = w.lines(&crate::render::Theme::dark(), 76).iter().flatten().map(|(t, _, _)| t.as_str()).collect();
            assert!(text.contains("xyz: no longer in pi's manifest") && text.contains("pi: deepseek"), "{text}");
            assert_eq!(enter(&mut w), Out::Save(Some(only(&["pi/deepseek"])), false), "a gone provider is dropped on save");
            for gone in [&["pi/xyz"][..], &["foo"]] {
                app.pane_mut(1).unwrap().isolation = only(gone);
                let mut w = open(&app, IsolationTarget::Pane(1));
                let out = enter(&mut w);
                assert_eq!(out, Out::Save(Some(only(&[])), false), "{gone:?}: never pi");
                app.isolation_outcome(w, out);
                assert_eq!((app.notice.as_deref(), &app.pane(1).unwrap().isolation), (Some("no provider is chosen"), &only(gone)), "{gone:?}: refused, the pane unchanged");
            }
        });
    }

    #[test]
    fn rename_reads_the_label_of_a_pane_in_another_tab() {
        let mut app = named();
        for (id, want) in [(4, "coder"), (3, "reader")] {
            let o = app.run_action(Action::RenamePane, &MenuCtx::Pane(id));
            assert!(matches!(&o, Overlay::Prompt(p, Ask::RenamePane(i)) if p.value == want && *i == id), "pane {id}");
        }
    }

    #[test]
    fn an_unnamed_tab_is_shown_with_what_runs_in_it_and_a_named_one_by_its_name() {
        let app = App::new(Config::default());
        let repo = std::env::temp_dir().join(format!("nerd-tab-work-{}", std::process::id()));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/31\n").unwrap();
        let mut p = crate::app::snapshots::agent_pane(&app, 1, AgentState::Idle, 0);
        p.term.feed("\x1b]0;\u{2802} Fix tab names\x07".as_bytes());
        let mut tab = Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, p)]), isolation_new: None };
        assert_eq!(tab.work().as_deref(), Some("Fix tab names"), "the agent's topic, its spinner off");
        let p = tab.panes.get_mut(&1).unwrap();
        p.term.feed("\x1b]0;\u{2733} Claude Code\x07".as_bytes());
        assert_eq!(tab.work().as_deref(), Some("claude"), "its own name is no topic; / is no repository");
        let p = tab.panes.get_mut(&1).unwrap();
        p.term.feed("\x1b]0;\u{2802} Review \u{202E}the diff (12s)\x07".as_bytes());
        assert_eq!(tab.work().as_deref(), Some("Review the diff"), "no direction mark, no counter that would move the tabs each second");
        let p = tab.panes.get_mut(&1).unwrap();
        (p.agent, p.command, p.cwd) = (None, "zsh".into(), repo.join(".git").parent().unwrap().to_path_buf());
        p.term.feed("\x1b]0;user@host:~\x07".as_bytes());
        assert_eq!(tab.work().as_deref(), Some("zsh · feat/31"), "a shell's title is not read: its program and branch");
        let p = tab.panes.get_mut(&1).unwrap();
        p.command = "ssh".into();
        assert_eq!(tab.work().as_deref(), Some("ssh"), "a remote shell is not in this folder's branch");
        tab.name = Some("notes".into());
        assert_eq!((tab.work(), tab.label(0)), (None, "notes".to_string()), "a name given wins");
        tab.name = None;
        assert_eq!(tab.label(0), "1", "routes and menus keep the number, never the work");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_space_holds_nine_tabs() {
        let mut app = named();
        let full = |app: &App| app.spaces[0].tabs.len();
        assert!(app.tab_room());
        while full(&app) < MAX_TABS {
            let id = 90 + full(&app);
            app.spaces[0].tabs.push(Tab { name: None, layout: Layout::new(id), panes: HashMap::new(), isolation_new: None });
        }
        app.notice = None;
        app.run_action(Action::NewTab, &MenuCtx::Global);
        assert_eq!(full(&app), MAX_TABS, "no tenth tab");
        assert_eq!(app.notice.as_deref(), Some("a space holds at most 9 tabs: close one or open another space"));
        assert!(!app.tab_room());
        app.prefix = true;
        let shown = screen(&mut app);
        assert!(app.view.hits.new_tab.is_none(), "+ is greyed and answers no click");
        let last = app.view.hits.tabs.last().expect("the tabs are drawn").0;
        let top: Vec<char> = shown.lines().nth(last.y as usize).unwrap().chars().collect();
        assert_eq!(top[last.right() as usize + 2], '+', "the greyed + keeps its cells; nothing after it is drawn over it: {:?}", top.iter().collect::<String>());
        let menu = rows(app.tab_menu(0, (1, 1)));
        assert!(menu.iter().any(|r| r.starts_with("~New tab")), "New tab is greyed: {menu:?}");
    }

    #[test]
    fn click_targets_by_an_edge_show_the_hand_and_a_field_the_text_cursor() {
        use crate::pointer::{POINTER, TEXT};
        let mut app = named();
        screen(&mut app);
        let m = app.view.hits.sidebar_menu.expect("the sidebar's menu button");
        assert_eq!(app.pointer_at(app.screen, m.right() - 1, m.y), POINTER, "the sidebar's ≡ beside its edge answers a click");
        let (r, id) = *app.view.hits.sidebar_rows.first().expect("a pane's row");
        let (x, y) = (r.right() - 1, r.y);
        assert!(app.view.hits.sidebar_divider.is_some_and(|d| crate::mouse::near(d, x, y)), "the row's last cell is in the edge's slack");
        assert_eq!(app.pointer_at(app.screen, x, y), POINTER, "a pane's row by the sidebar's edge");
        let down = crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), column: x, row: y, modifiers: crossterm::event::KeyModifiers::NONE };
        assert!(matches!(app.router.route(down, &app.view.hits), crate::mouse::Action::FocusPane(p) if p == id), "and a click there focuses the pane, as the hand says");
        app.overlay = app.new_space_overlay();
        screen(&mut app);
        let f = match &app.overlay {
            Overlay::NewSpace(w) => w.field(app.screen),
            _ => panic!("New space is open"),
        };
        assert_eq!(app.pointer_at(app.screen, f.x + 1, f.y), TEXT, "a click puts the caret in the path");
        app.overlay = app.plugins_overlay();
        screen(&mut app);
        let b = *app.view.dialog.panel.buttons.first().expect("Plugins has buttons");
        assert_eq!(app.pointer_at(app.screen, b.x, b.y), POINTER, "a window's button");
    }

    #[test]
    fn the_sidebar_lists_held_mail_and_puts_no_mark_after_names() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let mut app = named();
        let held = letter_to((4, "coder"), (Some(1), "planner"), crate::mail::State::Held(crate::mail::Hold::Route));
        app.mail.add(held.clone());
        app.mail.add(letter_to((1, "planner"), (Some(3), "reader"), crate::mail::State::Queued));
        let shown = screen(&mut app);
        let side: Vec<String> = shown.lines().map(|l| l.chars().take(34).collect()).collect();
        assert!(!side.iter().any(|l| l.contains('\u{2709}')), "no envelope anywhere in the sidebar: {side:#?}");
        let row = |s: &str| side.iter().find(|l| l.contains(s)).cloned().unwrap_or_default();
        assert!(row("○ planner").trim_end_matches(['│', ' ']).ends_with("main"), "a name, then its tab: {side:#?}");
        let mail = row("coder → planner");
        assert!(mail.contains("● coder → planner · held"), "a held message needs you, marked as a blocked agent is: {side:#?}");
        let (r, _) = app.view.sidebar_mail[0].clone();
        assert_eq!(app.pointer_at(app.screen, r.x + 2, r.y), crate::pointer::POINTER, "a row a click opens shows the hand");
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), (r.x + 2, r.y));
        assert!(matches!(&app.overlay, Overlay::Messages(w) if w.message.as_deref() == Some(held.id.as_str())), "a click opens that message");
    }

    #[test]
    fn every_way_in_opens_the_held_message_and_an_answer_moves_on() {
        use crate::messages::{Click, Messages};
        use crossterm::event::{MouseButton, MouseEventKind};
        with_policy("held-view", || {
            let mut app = named();
            let held = || letter_to((4, "coder"), (Some(3), "reader"), crate::mail::State::Held(crate::mail::Hold::Route));
            let (first, second) = (held(), held());
            app.mail.add(first.clone());
            app.mail.add(second.clone());
            let showing = |app: &App| match &app.overlay {
                Overlay::Messages(w) => w.message.clone(),
                _ => None,
            };
            let left = MouseEventKind::Down(MouseButton::Left);
            // the sidebar, then the rail: Deliver gives the next of the pair, and the last one answered closes the window
            for rail in [false, true] {
                app.sidebar = !rail;
                app.overlay = Overlay::None;
                screen(&mut app);
                let (r, _) = app.view.sidebar_mail[0].clone();
                mouse_at(&mut app, left, (r.x, r.y));
                let shown = screen(&mut app);
                assert!(shown.contains("Held message") && shown.contains("a route asks you before"), "rail {rail}: {shown}");
                assert_eq!(showing(&app), Some(first.id.clone()), "rail {rail}");
            }
            click(&mut app, &Click::Act(MailAction::Deliver(first.id.clone())));
            screen(&mut app);
            assert_eq!(showing(&app), Some(second.id.clone()), "the next message of coder → reader");
            click(&mut app, &Click::Act(MailAction::Drop(second.id.clone())));
            screen(&mut app);
            assert!(!app.overlay.is_open(), "opened from the sidebar, nothing left: closed");
            // from the window: a held cell, a waiting row's head, Enter; nothing left goes back to the window
            app.sidebar = true;
            let (third, fourth) = (held(), held());
            app.mail.add(third.clone());
            app.mail.add(fourth.clone());
            type Way = (&'static str, fn(&mut App, &str));
            let ways: [Way; 3] = [
                ("a held cell", |app, id| click(app, &Click::Waiting(id.into()))),
                ("a waiting row's head", |app, id| {
                    screen(app);
                    let rows: Vec<Rect> = app.view.dialog.messages.hits.iter().filter(|(_, c)| *c == Click::Waiting(id.into())).map(|(r, _)| *r).collect();
                    assert_eq!(rows.len(), 2, "the cell and the row");
                    mouse_at(app, MouseEventKind::Down(MouseButton::Left), (rows[1].x, rows[1].y));
                }),
                ("Enter", |app, _| press(app, KeyCode::Enter)),
            ];
            for (way, open) in ways {
                app.overlay = app.run_action(Action::Messages, &MenuCtx::Global);
                screen(&mut app);
                zoom(&mut app, "work", Some("research"));
                open(&mut app, &third.id);
                assert!(screen(&mut app).contains("[Esc] back"), "{way}");
                assert_eq!(showing(&app), Some(third.id.clone()), "{way}");
                press(&mut app, KeyCode::Esc);
                assert!(matches!(&app.overlay, Overlay::Messages(w) if w.message.is_none()), "{way}: Escape goes back to the window");
            }
            app.overlay = app.run_action(Action::ShowInbox, &MenuCtx::Pane(3));
            screen(&mut app);
            press(&mut app, KeyCode::Enter);
            assert_eq!(showing(&app), Some(third.id.clone()), "Show inbox…: its rows open it too");
            screen(&mut app);
            letter(&mut app, "x");
            screen(&mut app);
            assert_eq!(showing(&app), Some(fourth.id.clone()));
            letter(&mut app, "x");
            screen(&mut app);
            assert!(matches!(&app.overlay, Overlay::Messages(w) if w.message.is_none() && w.inbox == Some(3)), "back in the inbox window");
            app.overlay = Overlay::Messages(Messages::new());
            screen(&mut app);
            assert!(screen(&mut app).contains("nothing waits"));
        });
    }

    #[test]
    fn settings_messages_rows_call_mail_act() {
        with_policy("settings-mail", || {
            let mut app = named();
            let choose = |app: &mut App, label: &str| {
                let mut s = crate::settings::Settings::new(&app.cfg);
                s.choose(label);
                let mut cfg = app.cfg.clone();
                let out = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut cfg);
                assert_eq!(serde_json::to_string(&cfg).unwrap(), serde_json::to_string(&app.cfg).unwrap(), "{label}: nothing in config.json");
                app.settings_outcome(s, out)
            };
            assert!(matches!(choose(&mut app, "Messaging"), Overlay::Settings(_)));
            assert!(!crate::policy::current().on, "messaging off");
            choose(&mut app, "Programs in panes may stop or update nerd");
            assert!(crate::policy::current().allow_from_panes);
            assert!(matches!(choose(&mut app, "Set up a topology…"), Overlay::Picker(..)));
            assert!(matches!(choose(&mut app, "Accounts…"), Overlay::Accounts(_)));
            app.client_inside = true;
            choose(&mut app, "Messaging");
            assert_eq!(app.notice.as_deref(), Some(INSIDE_REFUSED));
            assert!(!crate::policy::current().on, "unchanged from inside a pane");
        });
    }

    #[test]
    fn a_topology_is_picked_then_confirmed() {
        with_policy("topology", || {
            let mut app = named();
            app.overlay = app.topology_overlay(None);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            assert!(matches!(&app.overlay, Overlay::Picker(p, _) if p.title == "Pick the hub"));
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            let shown = screen(&mut app);
            assert!(shown.contains("coder → * allow") && shown.contains("* → coder allow") && shown.contains("* → * no"), "{shown}");
            press(&mut app, KeyCode::Enter);
            assert_eq!(routes(), ["coder → * allow", "* → coder allow", "* → * no"]);
        });
    }

    #[test]
    fn set_up_a_topology_from_the_messages_window_comes_back_to_it() {
        with_policy("topology-window", || {
            let mut app = named();
            let in_window = |app: &App| matches!(&app.overlay, Overlay::Messages(w) if !w.map_view);
            let open = |app: &mut App| {
                app.overlay = app.run_action(Action::Messages, &MenuCtx::Global);
                screen(app);
                letter(app, "t");
                assert!(matches!(&app.overlay, Overlay::Picker(p, _) if p.title == "Set up a topology"));
            };
            open(&mut app);
            press(&mut app, KeyCode::Esc);
            assert!(in_window(&app), "Escape at the presets");
            open(&mut app);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            assert!(matches!(&app.overlay, Overlay::Picker(p, _) if p.title == "Pick the hub"));
            press(&mut app, KeyCode::Esc);
            assert!(in_window(&app), "Escape at a name");
            open(&mut app);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            assert!(matches!(app.overlay, Overlay::Confirm(..)));
            press(&mut app, KeyCode::Esc);
            assert!(in_window(&app) && routes().is_empty(), "Escape at the confirmation writes nothing");
            open(&mut app);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Enter);
            assert!(in_window(&app), "a full pass");
            assert_eq!(routes(), ["coder → * allow", "* → coder allow", "* → * no"]);
            // from Settings the way out is unchanged
            app.overlay = app.topology_overlay(None);
            press(&mut app, KeyCode::Esc);
            assert!(!app.overlay.is_open());
        });
    }

    #[test]
    fn every_protected_action_is_refused_from_a_window_inside_a_pane() {
        use crate::messages::{Click, Messages};
        use crossterm::event::{MouseButton, MouseEventKind};
        with_policy("inside", || {
            let mut app = named();
            app.mail_act(MailAction::SetRoute { from: crate::policy::Scope::Pane("planner".into()), to: crate::policy::Scope::Pane("reader".into()), action: Some(crate::policy::Action::Ask), until: None }, false).unwrap();
            app.mail_act(MailAction::SetRoute { from: crate::policy::Scope::Pane("planner".into()), to: crate::policy::Scope::Space("research".into()), action: Some(crate::policy::Action::Ask), until: None }, false).unwrap();
            app.edit_policy(|p| p.accounts.push(crate::policy::Account { name: "scout".into(), uid: 502 })).unwrap();
            let held = letter_to((4, "coder"), (Some(3), "reader"), crate::mail::State::Held(crate::mail::Hold::Route));
            let request = letter_to((3, "reader"), (Some(1), "planner"), crate::mail::State::Held(crate::mail::Hold::RouteRequest));
            app.mail.add(held.clone());
            app.mail.add(request.clone());
            app.client_inside = true;
            let before = crate::policy::current();
            let refused = |app: &mut App, what: &str| {
                assert_eq!(app.notice.take().as_deref(), Some(INSIDE_REFUSED), "{what}");
                assert_eq!(*crate::policy::current(), *before, "{what}");
            };
            let open = |app: &mut App, w: Messages| {
                app.overlay = Overlay::Messages(w);
                screen(app);
            };
            let click = |app: &mut App, h: Click| {
                let at = spot(app, &h);
                mouse_at(app, MouseEventKind::Down(MouseButton::Left), at);
            };

            app.overlay = app.run_action(Action::RenamePane, &MenuCtx::Pane(1));
            app.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            letter(&mut app, "boss");
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "Rename pane…");

            open(&mut app, Messages::new());
            click(&mut app, Click::Zoom(Some(("work".into(), Some("work".into())))));
            screen(&mut app);
            let c = cell(&app, "planner", "coder");
            click(&mut app, c);
            refused(&mut app, "a click on a cell");
            click(&mut app, Click::Line(1));
            refused(&mut app, "a click on a route chip");
            open(&mut app, Messages::on(Some("planner".into()), false));
            // the rows are under the matrix
            press(&mut app, KeyCode::PageDown);
            press(&mut app, KeyCode::PageDown);
            screen(&mut app);
            let row = MailAction::SetRoute { from: crate::policy::Scope::Pane("planner".into()), to: crate::policy::Scope::Pane("coder".into()), action: Some(crate::policy::Action::No), until: None };
            click(&mut app, Click::Act(row));
            refused(&mut app, "a row's button");
            let mode = MailAction::SetRoute { from: crate::policy::Scope::Pane("planner".into()), to: crate::policy::Scope::Pane("reader".into()), action: None, until: None };
            click(&mut app, Click::Act(mode));
            refused(&mut app, "[mode]");
            letter(&mut app, "m");
            refused(&mut app, "the mode");
            for (k, what) in [("d", "deliver"), ("h", "deliver, allow 1 hour"), ("x", "drop")] {
                open(&mut app, Messages::at(held.id.clone()));
                letter(&mut app, k);
                refused(&mut app, what);
            }
            open(&mut app, Messages::at(held.id.clone()));
            letter(&mut app, "r");
            letter(&mut app, "ok");
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "reply");
            assert!(matches!(app.overlay, Overlay::Messages(_)), "back in the window after the prompt");
            for (h, what) in [
                (Click::Act(MailAction::Deliver(held.id.clone())), "the view's deliver"),
                (Click::Act(MailAction::DeliverAllow(held.id.clone())), "the view's deliver, allow 1 hour"),
                (Click::Act(MailAction::Drop(held.id.clone())), "the view's drop"),
            ] {
                open(&mut app, Messages::at(held.id.clone()));
                click(&mut app, h);
                refused(&mut app, what);
                assert_eq!(app.mail.get(&held.id).map(|m| m.state.clone()), Some(crate::mail::State::Held(crate::mail::Hold::Route)), "{what}");
            }
            open(&mut app, Messages::at(held.id.clone()));
            click(&mut app, Click::Reply(held.id.clone()));
            letter(&mut app, "ok");
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "the view's reply");
            screen(&mut app);
            assert!(matches!(&app.overlay, Overlay::Messages(w) if w.message.as_deref() == Some(held.id.as_str())), "the view stays after a refusal");
            open(&mut app, Messages::at(request.id.clone()));
            letter(&mut app, "a");
            refused(&mut app, "a route request's answer");
            click(&mut app, Click::Act(MailAction::AnswerRequest { id: request.id.clone(), action: crate::policy::Action::No }));
            refused(&mut app, "the view's no");
            open(&mut app, Messages::new());
            letter(&mut app, "b");
            letter(&mut app, "all");
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "Broadcast…");

            app.overlay = app.run_action(Action::SendMessage, &MenuCtx::Pane(3));
            letter(&mut app, "hi");
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "Send message…");

            app.overlay = app.run_action(Action::Isolation, &MenuCtx::Pane(1));
            screen(&mut app);
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "Isolation…");
            assert!(matches!(app.overlay, Overlay::Isolation(_)), "the window stays to say why");
            app.overlay = app.run_action(Action::IsolationNew, &MenuCtx::Tab(0));
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "Isolation for new panes…");

            app.overlay = Overlay::Accounts(crate::isolation_ui::Accounts::for_name("scout"));
            letter(&mut app, "x");
            refused(&mut app, "remove an account");
            letter(&mut app, "a");
            letter(&mut app, "nobody");
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "admit an account");

            for label in ["Messaging", "Programs in panes may stop or update nerd"] {
                let mut s = crate::settings::Settings::new(&app.cfg);
                s.choose(label);
                let mut cfg = app.cfg.clone();
                let out = s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut cfg);
                app.overlay = app.settings_outcome(s, out);
                refused(&mut app, label);
            }
            app.overlay = app.topology_overlay(None);
            press(&mut app, KeyCode::Enter);
            press(&mut app, KeyCode::Enter);
            refused(&mut app, "a topology");

            // Plugins, through their window and through Search: only turning one off is left to a window inside a pane.
            use crate::plugin_list::{Act, Out};
            crate::install::place(crate::install::stage_add(&plugin_repo("plug").to_string_lossy(), None, true).unwrap()).unwrap();
            std::fs::create_dir_all(crate::plugins::data_dir("plug")).unwrap();
            std::fs::create_dir_all(crate::catalog::dir().join("plugins")).unwrap();
            let entry = serde_json::json!({ "title": "Todos", "url": "https://github.com/me/todos.git", "tag": "v1.0.0", "commit": "a".repeat(40), "version": "1.0.0", "risk": 0, "review": "checked" });
            std::fs::write(crate::catalog::dir().join("plugins/todos.json"), entry.to_string()).unwrap();
            let act = |app: &mut App, name: &str, a: Act| {
                let Overlay::Plugins(w) = app.run_action(Action::Plugins, &MenuCtx::Global) else { panic!("it opens") };
                app.overlay = app.plugins_outcome(w, Out::Act(name.into(), a));
            };
            let off = || crate::install::read_off().unwrap().contains_key("plug");
            act(&mut app, "plug", Act::Off);
            assert!(off() && app.notice.is_none(), "turning off is allowed");
            act(&mut app, "plug", Act::On);
            refused(&mut app, "Turn on");
            assert!(off());
            act(&mut app, "plug", Act::Update);
            refused(&mut app, "Update");
            act(&mut app, "todos", Act::Install);
            refused(&mut app, "Install");
            assert!(app.plugin_job.is_none(), "no fetch started");
            assert!(matches!(app.overlay, Overlay::Plugins(_)), "the window stays to say why");
            for (k, what) in [("y", "Remove"), ("d", "Remove with its data")] {
                act(&mut app, "plug", Act::Remove);
                assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::RemovePlugin(_))), "{what} asks");
                letter(&mut app, k);
                refused(&mut app, what);
            }
            assert!(crate::paths::state_root().join("plugins/plug").is_dir() && crate::plugins::data_dir("plug").is_dir());
            app.plugins_back = None;
            staged_by_a_pane("other");
            app.ask_staged_plugin();
            click_yes(&mut app);
            refused(&mut app, "the install question");
            assert!(!crate::paths::state_root().join("plugins/other").exists());
            search_for(&mut app, "plug");
            for _ in 0..4 {
                press(&mut app, KeyCode::Tab);
            }
            assert_eq!(find(&app).tab, Some(crate::find::Group::Plugins));
            press(&mut app, KeyCode::Enter);
            assert_eq!(find(&app).note, Some((true, INSIDE_REFUSED.to_string())), "Turn on from Search, said in the window");
            assert!(screen(&mut app).contains("Not from a window inside a pane"), "wrapped in the window");
            assert!(off() && app.notice.is_none() && *crate::policy::current() == *before);
            for _ in 0..4 {
                press(&mut app, KeyCode::Backspace);
            }
            letter(&mut app, "todos");
            press(&mut app, KeyCode::Enter);
            let Overlay::Plugins(w) = std::mem::replace(&mut app.overlay, Overlay::None) else { panic!("a catalog plugin opens the Plugins window") };
            app.overlay = app.plugins_outcome(w, Out::Act("todos".into(), Act::Install));
            refused(&mut app, "Install from Search's Plugins window");

            assert_eq!(app.pane(1).unwrap().label.as_deref(), Some("planner"));
            assert!(app.pane(1).unwrap().isolation.is_open());
            assert_eq!(app.spaces[0].tabs[0].isolation_new, None);
            assert_eq!(app.mail.get(&held.id).unwrap().state, crate::mail::State::Held(crate::mail::Hold::Route));
        });
    }

    #[test]
    fn a_prompt_draws_its_action_and_cancel_and_a_click_on_each_does_what_the_key_does() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        crate::session::tests::with_temp_state_dir("prompt-buttons", || {
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 160, 30);
            let click = |app: &mut App, label: &str| {
                let shown = screen(app);
                let (x, y) = find_on_screen(&shown, label).unwrap_or_else(|| panic!("{label} is drawn:\n{shown}"));
                assert_eq!(app.pointer_at(app.screen, x, y), crate::pointer::POINTER, "{label}: the pointer says it is a button");
                app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::NONE }, app.screen);
            };
            let named = |app: &App| app.space().and_then(|s| s.name.clone());
            let ask = |app: &mut App| app.overlay = app.run_action(Action::Rename, &MenuCtx::Space(0));
            ask(&mut app);
            let shown = screen(&mut app);
            assert!(shown.contains("[Enter] rename") && shown.contains("[Esc] cancel") && !shown.contains("[Esc] close"), "{shown}");
            for ch in "zed".chars() {
                app.key(crossterm::event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            }
            click(&mut app, "[Esc] cancel");
            assert!(!app.overlay.is_open() && named(&app).as_deref() != Some("zed"), "cancel changes nothing");
            ask(&mut app);
            for ch in "zed".chars() {
                app.key(crossterm::event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            }
            click(&mut app, "[Enter] rename");
            assert!(!app.overlay.is_open() && named(&app).is_some_and(|n| n.ends_with("zed")), "the action submits: {:?}", named(&app));
            ask(&mut app);
            app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 0, row: 0, modifiers: KeyModifiers::NONE }, app.screen);
            assert!(!app.overlay.is_open(), "a click outside closes");
        });
    }

    #[test]
    fn a_confirmation_names_its_action_and_esc_cancels() {
        crate::config::tests::with_temp_home(|| {
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 160, 30);
            app.update_available = true;
            // an agent to ask about: with none, the install window is not opened
            std::fs::create_dir_all(crate::paths::home().unwrap().join(".gemini")).unwrap();
            let key = std::path::PathBuf::from("/tmp/x");
            let cases = vec![
                (app.confirm_overlay(Pending::ClosePane), "[Enter] close pane"),
                (app.confirm_overlay(Pending::CloseTab(0)), "[Enter] close tab"),
                (app.confirm_overlay(Pending::CloseSpace(0)), "[Enter] close space"),
                (app.confirm_overlay(Pending::CloseGroup(key.clone())), "[Enter] close group"),
                (app.confirm_overlay(Pending::RemoveWorktree(0)), "[Enter] delete checkout"),
                (app.confirm_overlay(Pending::DeletePath(key)), "[Enter] delete "),
                (app.detach_overlay(), "[Enter] detach"),
                (app.disconnect_overlay(), "[Enter] disconnect everyone"),
                (app.install_hook_overlay(), "[Enter] install hooks"),
                (app.remove_hook_overlay(), "[Enter] remove hooks"),
            ];
            for (overlay, want) in cases {
                app.overlay = overlay;
                let shown = screen(&mut app);
                assert!(shown.contains(want) && shown.contains("[Esc] cancel"), "{want}:\n{shown}");
                assert!(!shown.contains("[Enter] yes") && !shown.contains("[Esc] no "), "{want}: no bare yes and no:\n{shown}");
            }
            app.overlay = app.detach_overlay();
            let shown = screen(&mut app);
            assert!(shown.contains("Close this window? The server and everything in it"), "{shown}");
            let (x, y) = find_on_screen(&shown, "[Esc] cancel").unwrap();
            let down = crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::NONE };
            app.mouse(down, app.screen);
            assert!(!app.overlay.is_open() && app.quit.is_none(), "the cancel button is clickable and detaches nothing");
            app.overlay = app.detach_overlay();
            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
            assert!(app.quit.is_some(), "y still answers yes");
        });
    }

    #[test]
    fn windows_are_titled_after_the_menu_item_that_opens_them() {
        let mut app = with_one_space();
        app.screen = Rect::new(0, 0, 160, 30);
        app.caps.connects = true;
        app.cfg.remotes = serde_json::json!([{"name": "studio", "host": "me@studio.local"}]);
        app.overlay = app.run_action(Action::Servers, &MenuCtx::Global);
        let (text, _) = frame(&mut app);
        assert!(text.contains("─ Servers ─"), "{text}");
        app.remote_ask = Some(("studio".into(), Instant::now() + std::time::Duration::from_secs(9)));
        app.remote_listed("studio".into(), Err("no route".into()), true, true);
        let Overlay::Confirm(c, _) = &app.overlay else { panic!("an error window") };
        assert_eq!(c.title, "Can't reach studio");
        for window in [true, false] {
            app.remote_ask = Some(("studio".into(), Instant::now() + std::time::Duration::from_secs(9)));
            app.remote_listed("studio".into(), Err("ssh to studio failed: Host key verification failed.".into()), window, true);
            let Overlay::Confirm(c, _) = &app.overlay else { panic!("an error window") };
            assert!(c.body.contains("Host key verification failed. ") && !c.body.contains(".."), "one full stop after what ssh said: {}", c.body);
        }
        app.key(crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        if let Some(w) = app.servers_window() {
            w.choose("m:studio");
            w.key(crossterm::event::KeyEvent::from(KeyCode::Enter), Rect::new(0, 0, 160, 30));
        }
        app.remote_ask = Some(("studio".into(), Instant::now() + std::time::Duration::from_secs(9)));
        app.remote_listed("studio".into(), Err("ssh to studio failed: Host key verification failed.".into()), true, true);
        app.key(crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let (text, _) = frame(&mut app);
        assert!(text.contains("needs a terminal: ssh asks for a password or a host key"), "the machine's row says what ssh needs: {text}");
        assert!(!text.contains("ssh to studio failed"), "and does not call it a failure: {text}");
        assert!(text.contains("failed).") && !text.contains("failed.)"), "ssh's own full stop is not kept inside the brackets: {text}");
        let Overlay::Confirm(c, _) = app.open_remote("studio", Some("1"), false) else { panic!("the command to copy") };
        assert_eq!(c.title, "Open a server", "the machine was reached; only the window cannot be opened");
        app.update_available = true;
        let Overlay::Confirm(c, _) = app.update_overlay() else { panic!("a question") };
        assert_eq!(c.title, "Update nerd");
    }

    #[test]
    fn the_multiplexer_is_named_as_it_is_in_the_dialog_and_in_the_menu() {
        let mut app = with_one_space();
        app.caps.mux = true;
        app.screen = Rect::new(0, 0, 160, 30);
        let label = |app: &App| {
            let Overlay::Menu(m, _) = app.global_menu((0, 0)) else { panic!("a menu") };
            m.items.iter().map(|i| i.label.clone()).find(|l| l.starts_with("Open outside")).unwrap()
        };
        assert_eq!(label(&app), "Open outside tmux…");
        app.overlay = app.tmux_offer();
        let shown = screen(&mut app);
        assert!(shown.contains("nerd is inside tmux"), "{shown}");
        app.caps.screen = true;
        assert_eq!(label(&app), "Open outside screen…");
        app.overlay = app.tmux_offer();
        let shown = screen(&mut app);
        assert!(shown.contains("nerd is inside screen") && !shown.contains("tmux"), "{shown}");
    }

    #[test]
    fn a_send_reads_each_commented_file_again_in_its_own_diff() {
        use super::lifecycle::{git_work, GitAsk, GitFound};
        let dir = crate::git::tests::init_repo("review-send");
        std::fs::write(dir.join("README.md"), "test\nnow\n").unwrap();
        let files = vec![("README.md".to_string(), false), ("README.md".to_string(), true)];
        let found = git_work(vec![GitAsk::ReviewSend { pane: 4, req: 9, root: dir.clone(), files }]);
        let [GitFound::ReviewSend { pane: 4, req: 9, diffs }] = &found[..] else { panic!("one answer") };
        assert_eq!(diffs.len(), 2);
        assert!(diffs.iter().all(|(p, _, text)| p == "README.md" && text.contains("+now")), "{diffs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_changes_shows_the_hand_over_every_click_target_and_takes_only_its_own_answers() {
        use super::lifecycle::GitFound;
        use crate::git::{Changed, ReviewBase};
        let mut app = with_one_space();
        let area = app.screen;
        let mut w = crate::review::Review::new(1, Some("coder".into()), "/r".into());
        let base = ReviewBase { branch: Some("main".into()), since: Some("abc".into()), head: "def".into() };
        w.take_files(true, base.clone(), vec![Changed { path: "src/a.rs".into(), added: 1, removed: 1 }]);
        app.overlay = Overlay::Review(Box::new(w));
        let diff = "@@ -1 +1 @@\n-old\n+new\n";
        assert!(!app.apply_git(GitFound::ReviewDiff { pane: 2, since: true, path: "src/a.rs".into(), text: diff.into() }), "another pane's answer");
        assert!(!app.apply_git(GitFound::ReviewDiff { pane: 1, since: true, path: "b.rs".into(), text: diff.into() }), "another file's answer");
        assert!(!app.apply_git(GitFound::ReviewDiff { pane: 1, since: false, path: "src/a.rs".into(), text: diff.into() }), "the other diff's answer");
        assert!(!app.apply_git(GitFound::Review { pane: 2, since: true, base, files: Vec::new() }), "another pane's files");
        assert!(app.apply_git(GitFound::ReviewDiff { pane: 1, since: true, path: "src/a.rs".into(), text: diff.into() }));
        app.reviews.insert(1, vec![crate::review::Comment { file: "src/a.rs".into(), line: 1, old: false, quote: "new".into(), text: "why".into(), outdated: false, since: true }]);
        let _ = screen(&mut app);
        let hits = app.view.dialog.review.hits.clone();
        for want in [crate::review::Click::File(0), crate::review::Click::Fold(0), crate::review::Click::Line(1), crate::review::Click::Edit(0), crate::review::Click::Delete(0), crate::review::Click::Since(false), crate::review::Click::Send] {
            assert!(hits.iter().any(|(_, h)| *h == want), "{want:?} drawn");
        }
        for (r, h) in &hits {
            let want = if *h == crate::review::Click::Divider { crate::pointer::EW } else { crate::pointer::POINTER };
            assert_eq!(app.pointer_at(area, r.x, r.y), want, "{h:?}");
        }
        let close = app.view.dialog.review.close;
        assert_eq!(app.pointer_at(area, close.x, close.y), crate::pointer::POINTER, "the close button");
    }

    #[test]
    fn the_pointer_says_what_a_click_or_a_drag_will_do_and_is_sent_only_when_it_changes() {
        use crate::pointer::*;
        let mut app = with_one_space();
        let area = app.screen;
        let _ = screen(&mut app);
        let h = &mut app.view.hits;
        h.tabs = vec![(Rect::new(40, 0, 8, 1), 0)];
        h.sidebar_divider = Some(Rect::new(34, 2, 1, 30));
        h.borders = vec![
            crate::layout::Border { dir: crate::layout::Dir::Horizontal, rect: Rect::new(70, 2, 1, 30), path: vec![] },
            crate::layout::Border { dir: crate::layout::Dir::Vertical, rect: Rect::new(36, 20, 30, 1), path: vec![] },
        ];
        let pane = super::snapshots::agent_pane(&app, 1, crate::term::AgentState::Idle, 0);
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.view.hits.panes = vec![crate::mouse::PaneHit {
            id: 1,
            rect: Rect::new(36, 2, 34, 18),
            inner: Rect::new(37, 3, 32, 16),
            wants_mouse: false,
            mouse_mode: crate::term::MouseProtocolMode::None,
            wheel: crate::term::WheelRouting::Scrollback,
        }];
        let at = |app: &App, x, y| app.pointer_at(area, x, y);
        assert_eq!(at(&app, 42, 0), POINTER, "a tab");
        assert_eq!(at(&app, 34, 10), EW, "the sidebar's edge");
        assert_eq!(at(&app, 70, 10), EW, "a border between panes side by side");
        assert_eq!(at(&app, 40, 20), NS, "a border between panes one over the other");
        assert_eq!(at(&app, 40, 5), TEXT, "a pane's text");
        assert_eq!(at(&app, 36, 2), DEFAULT, "a pane's frame");
        app.spaces[0].tabs[0].panes.get_mut(&1).unwrap().term.feed(b"\x1b]22;grab\x07");
        assert_eq!(at(&app, 40, 5), "grab", "the program's own shape over its pane");

        app.to_client.clear();
        app.point(area, 42, 0);
        app.point(area, 43, 0);
        assert_eq!(app.to_client, osc(POINTER), "once, not per motion");
        app.point(area, 40, 5);
        assert!(app.to_client.ends_with(&osc("grab")));
        app.caps.mux = true;
        app.to_client.clear();
        app.point(area, 42, 0);
        assert!(app.to_client.is_empty(), "inside tmux nothing is sent");

        app.caps.mux = false;
        app.overlay = app.confirm_overlay(Pending::CloseTab(0));
        let _ = screen(&mut app);
        let yes = app.view.dialog.rects[0];
        assert_eq!(at(&app, yes.x + 1, yes.y), POINTER, "a dialog's button");
        assert_eq!(at(&app, 0, 39), DEFAULT, "outside it, under the dialog");

        app.overlay = Overlay::None;
        app.open_context_menu(40, 5);
        let Overlay::Menu(m, _) = &app.overlay else { panic!("a menu") };
        let r = m.rect(area);
        assert_eq!(at(&app, r.x + 2, r.y + 1), POINTER, "a menu item");
        assert_eq!(at(&app, r.x, r.y), DEFAULT, "the menu's frame");
    }

    #[test]
    fn marks_for_a_space_no_longer_active_are_ignored() {
        let dir = std::env::temp_dir().join(format!("nerd-marks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let mut app = with_one_space();
        app.spaces[0].cwd = dir.clone();
        app.toggle_tree();
        app.tree_mut().unwrap().set_view(crate::tree::View::Changes);
        let marks: HashMap<PathBuf, char> = [(dir.join("a.txt"), 'M')].into();
        assert!(!app.apply_git(GitFound::Marks(PathBuf::from("/elsewhere"), marks.clone())), "another space's marks");
        assert!(app.tree().unwrap().wanted().is_none(), "nothing listed from them");
        assert!(app.apply_git(GitFound::Marks(dir.clone(), marks)), "the active space's marks");
        assert!(app.tree().unwrap().wanted().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_the_process_table_found_is_what_the_pane_shows() {
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, Default::default());
        app.spaces[0].tabs[0].panes.insert(1, pane);
        let shell = crate::detect::Foreground { pid: 9, command: "zsh".into(), argv: vec!["-zsh".into()], agent: None };
        let found = |id, fg: Option<crate::detect::Foreground>| Probed { id, fg, hook: None, session: None, key: [None, None], activity: None, free: false, cwd: None, mtimes: Vec::new() };
        assert!(app.apply_foregrounds(vec![found(1, Some(shell.clone()))]), "the agent left");
        assert_eq!(app.pane(1).map(|p| p.label()), Some("zsh".into()));
        assert!(!app.apply_foregrounds(vec![found(1, Some(shell)), found(99, None)]), "nothing new, and a pane gone is skipped");
        // The hook says the agent that came back waits on the human, within the second it asked.
        let claude = crate::detect::Foreground { pid: 10, command: "claude".into(), argv: vec!["claude".into()], agent: Some("claude".into()) };
        assert!(app.apply_foregrounds(vec![Probed { hook: Some(AgentState::Blocked), ..found(1, Some(claude)) }]));
        assert_eq!(app.pane(1).map(|p| (p.label(), p.term.state())), Some(("claude".into(), AgentState::Blocked)));
    }

    #[test]
    fn a_program_killed_with_the_mouse_on_leaves_the_shell_without_it() {
        use super::model::mouse_step;
        // (left on, shell in front, wants the mouse) -> (left on, turn it off)
        assert_eq!(mouse_step(false, false, true), (true, false), "a program in front turned it on: remembered, kept");
        assert_eq!(mouse_step(true, true, true), (false, true), "killed with it on, the shell is back: off");
        assert_eq!(mouse_step(true, false, false), (false, false), "the program turned it off itself before leaving");
        assert_eq!(mouse_step(false, true, true), (false, false), "the shell turned it on itself: kept");
        assert_eq!(mouse_step(true, true, false), (false, false), "already off: nothing to do");
    }

    #[test]
    fn a_copy_keeps_what_was_already_queued_for_the_client() {
        let mut app = with_one_space();
        let mut pane = agent_pane(&app, 1, Default::default());
        pane.term.feed(b"hello");
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.to_client = b"LOGO".to_vec();
        app.copy_selection(&crate::select::Selection { pane: 1, start: (0, 0), end: (0, 4) });
        app.tree_outcome(crate::tree::Outcome::CopyPath("/tmp/x".into()));
        let sent = String::from_utf8_lossy(&app.to_client).into_owned();
        assert!(sent.starts_with("LOGO"), "{sent:?}");
        assert_eq!(sent.matches("\x1b]52;c;").count(), 2, "{sent:?}");
    }

    /// The focused pane of the first tab, with what the app writes to its pty readable back.
    fn listening_pane(app: &mut App) -> std::os::unix::net::UnixStream {
        use std::os::fd::IntoRawFd;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut pane = agent_pane(app, 1, Default::default());
        pane.pty = Pty::adopt(1, theirs.into_raw_fd(), None, 80, 24, app.bell.clone(), None).unwrap();
        app.spaces[0].tabs[0].panes.insert(1, pane);
        ours.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        ours
    }

    fn written(s: &mut std::os::unix::net::UnixStream) -> Vec<u8> {
        use std::io::Read;
        let mut b = [0u8; 64];
        s.read(&mut b).map(|n| b[..n].to_vec()).unwrap_or_default()
    }

    #[test]
    fn a_click_on_a_menu_item_keeps_its_release_from_the_pane_under_it() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = with_one_space();
        let mut pane = listening_pane(&mut app);
        app.pane_mut(1).unwrap().term.feed(b"\x1b[?1000h\x1b[?1006h");
        app.screen = Rect::new(0, 0, 120, 30);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|f| {
            crate::ui::frame(f, &mut app);
        })
        .unwrap();
        let click = |app: &mut App, down: bool, (column, row): (u16, u16)| {
            let kind = if down { MouseEventKind::Down(MouseButton::Left) } else { MouseEventKind::Up(MouseButton::Left) };
            app.mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }, app.screen);
        };
        // everything written until the pane goes quiet; an SGR release ends in `m`, a press in `M`
        let drain = |s: &mut std::os::unix::net::UnixStream| {
            let mut all = Vec::new();
            loop {
                let b = written(s);
                if b.is_empty() {
                    break all;
                }
                all.extend(b);
            }
        };
        let release = |b: &[u8]| String::from_utf8_lossy(b).split("\x1b[<").any(|e| e.ends_with('m'));
        // the "Search in pane" row of the pane menu, opened over the pane
        let item = |app: &mut App| {
            app.overlay = app.pane_menu(1, (70, 3));
            let Overlay::Menu(m, _) = &app.overlay else { panic!("a menu") };
            let r = m.rect(app.screen);
            let row = (r.y..r.bottom()).find(|y| m.points_at(app.screen, r.x + 2, *y)).expect("an item to click");
            (r.x + 2, row)
        };
        let at = item(&mut app);
        app.overlay = Overlay::None;
        click(&mut app, true, at);
        click(&mut app, false, at);
        assert!(release(&drain(&mut pane)), "with no menu the press and the release are the program's: the spot is over the pane");
        let at = item(&mut app);
        click(&mut app, true, at);
        assert!(!matches!(app.overlay, Overlay::Menu(..)), "the menu acts on the press and closes");
        click(&mut app, false, at);
        assert!(!release(&drain(&mut pane)), "the release of a press nerd's menu took never reaches the program");
        app.overlay = Overlay::None;
        click(&mut app, true, at);
        click(&mut app, false, at);
        assert!(release(&drain(&mut pane)), "a press the program takes is followed by its release again");
    }

    #[test]
    fn the_prefix_is_a_choice_and_resolves_through_the_option_table() {
        use crate::config::Prefix;
        let mut app = with_one_space();
        let mut pane = listening_pane(&mut app);
        let ctrl = |c| crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let bare = |c| crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        assert_eq!(app.cfg.prefix, Prefix::CtrlB, "on by default");
        app.cfg.prefix = Prefix::Off;
        app.key(ctrl('b'));
        assert_eq!(written(&mut pane), [0x02], "off: control+b is the shell's");

        app.cfg.prefix = Prefix::CtrlB;
        let sidebar = app.sidebar;
        app.key(ctrl('и'));
        assert!(app.prefix, "control and the B key arms it on a Russian layout");
        app.key(ctrl('и'));
        assert_eq!(written(&mut pane), [0x02], "and twice reaches the pane there too");
        let tree = app.tree().is_some();
        app.key(ctrl('и'));
        app.key(bare('е'));
        assert_eq!(app.tree().is_some(), !tree, "then the T key, printing е, is option+T");
        app.key(ctrl('b'));
        app.key(bare('T'));
        assert_eq!(app.tree().is_some(), tree, "and its case does not matter");
        app.key(ctrl('b'));
        app.key(bare('s'));
        assert_eq!(app.sidebar, !sidebar, "on: then s is option+S");
        assert!(written(&mut pane).is_empty(), "and neither half reached the pane");

        app.key(ctrl('b'));
        app.key(bare('j'));
        assert_eq!(written(&mut pane), b"j", "a letter bound to nothing is typed, not swallowed");
        app.key(ctrl('b'));
        app.key(bare('x'));
        assert_eq!(written(&mut pane), b"x", "a tree letter is the tree's only while the tree has the keys");

        app.key(ctrl('b'));
        app.key(ctrl('b'));
        assert_eq!(written(&mut pane), [0x02], "twice sends it through");

        app.key(ctrl('b'));
        app.mouse(
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 60,
                row: 20,
                modifiers: KeyModifiers::NONE,
            },
            app.screen,
        );
        app.key(bare('s'));
        assert_eq!(app.sidebar, !sidebar, "a click between the halves cancels the chord");
        assert_eq!(written(&mut pane), b"s");

        app.cfg.prefix = Prefix::CtrlA;
        app.key(ctrl('a'));
        app.key(bare('s'));
        assert_eq!(app.sidebar, sidebar, "control+a works the same way");
    }

    #[test]
    fn the_sidebar_shows_no_cursor_once_the_keys_have_left() {
        use ratatui::backend::TestBackend;
        let mut app = with_one_space();
        let _pane = listening_pane(&mut app);
        let slab_or_bar = |app: &mut App| {
            let mut term = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
            term.draw(|f| {
                crate::ui::frame(f, app);
            })
            .unwrap();
            let buf = term.backend().buffer().clone();
            let (s, a) = (app.theme.slab, app.theme.accent);
            (0..40).any(|y| (1..app.cfg.sidebar_width - 1).any(|x| buf[(x, y)].bg == s || buf[(x, y)].bg == a))
        };
        slab_or_bar(&mut app); // the rows are known from the frame before
        app.enter(Focus::Sidebar);
        assert!(slab_or_bar(&mut app), "in the sidebar its cursor is drawn");
        app.enter(Focus::Panes);
        assert!(!slab_or_bar(&mut app), "entering again puts the cursor on the focused pane, so a left-behind row would lie");
    }

    #[test]
    fn option_and_a_sideways_arrow_is_the_shells_word_motion() {
        let mut app = with_one_space();
        let mut pane = listening_pane(&mut app);
        app.key(crossterm::event::KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.focus, Focus::Panes, "the sidebar is to the left, and option alone does not go there");
        assert!(!written(&mut pane).is_empty(), "the pane got the key");
    }

    fn sub_running(now: u64) -> crate::hook::Activity {
        use crate::hook::{Activity, Call, Outcome, Sub};
        let call = |tool: &str, target: &str, outcome| Call { id: String::new(), tool: tool.into(), target: target.into(), at: now, outcome, summary: String::new() };
        Activity {
            main: Some(call("Agent", "Find the callers", Outcome::Running)),
            subs: vec![Sub { id: "a1".into(), kind: "Explore".into(), task: "Find the callers".into(), started: now, last: now, stopped: None, calls: vec![call("Read", "src/client.rs", Outcome::Ok)] }],
            cut: false,
            wrote: Vec::new(),
        }
    }

    #[test]
    fn a_subagent_row_opens_its_run_as_a_section_of_its_pane() {
        use ratatui::backend::TestBackend;
        let now = crate::hook::now();
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, sub_running(now));
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.spaces[0].active_tab = 1;
        app.subagents_open.insert(1);
        let screen = Rect::new(0, 0, 120, 40);
        let draw = |app: &mut App| {
            let mut term = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
            term.draw(|f| {
                crate::ui::frame(f, app);
            })
            .unwrap();
            let buf = term.backend().buffer().clone();
            (0..40).map(|y| (0..120).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect::<String>()
        };
        let press = |x, y| crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        };
        let esc = crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let t = draw(&mut app);
        assert!(t.contains("● Explore · Read"), "the subagent's row: {t}");
        assert!(!t.contains("Agent Find the callers"), "no line of the agent's own call under its row: {t}");

        // the row first brings its pane forward, then opens the section in it
        let (r, _, _) = app.view.hits.sidebar_subagent_rows[0].clone();
        app.mouse(press(r.x + 3, r.y), screen);
        assert_eq!(app.spaces[0].active_tab, 0, "the parent pane's tab is shown");
        assert!(app.run.as_ref().is_some_and(|r| r.pane == 1 && r.id == "a1"));
        let t = draw(&mut app);
        let before: Vec<Rect> = app.view.hits.panes.iter().map(|p| p.rect).collect();
        let frame = before[0];
        let lines: Vec<Vec<char>> = t.lines().map(|l| l.chars().collect()).collect();
        let w = app.cfg.tree_width.min(frame.width - 24).max(20) + 4;
        let seam = (frame.right() - w) as usize;
        let top = frame.y as usize;
        assert_eq!(lines[top][seam], '┬', "the seam meets the pane's top edge: {}", t.lines().nth(top).unwrap());
        assert_eq!(lines[frame.bottom() as usize - 1][seam], '┴');
        assert!((top + 1..frame.bottom() as usize - 1).all(|y| lines[y][seam] == '│'), "and runs down the pane");
        assert_eq!(lines[top][frame.right() as usize - 1], '┐', "the pane's own corner stays");
        let head: String = lines[top][seam..].iter().collect();
        // whole seconds since `now`: a second may tick between the setup and the draw
        let fresh = head.contains(" · 0s ") || head.contains(" · 1s ");
        assert!(head.starts_with("┬─ claude · Explore") && fresh && head.contains(" ⊡ · × ─┐"), "{head:?}");
        assert!(t.contains("✓ Read(src/client.rs)") && t.contains("⎿ Done") && !t.contains("[Esc] close"), "{t}");

        // the pane keeps its size; its text simply goes on under the section
        let (x, y) = (seam as u16 + 3, top as u16 + 3);
        app.mouse(press(x, y), screen);
        assert!(app.run.is_some(), "a click inside the section is its own");
        let t = draw(&mut app);
        assert_eq!(app.view.hits.panes.iter().map(|p| p.rect).collect::<Vec<_>>(), before, "nothing on screen moves for it");

        // it follows the log
        let sub = &mut app.pane_mut(1).unwrap().activity.subs[0];
        sub.calls.push(crate::hook::Call { id: "t2".into(), tool: "Bash".into(), target: "cargo test".into(), at: now, outcome: crate::hook::Outcome::Running, summary: String::new() });
        let t2 = draw(&mut app);
        assert_ne!(t, t2);
        assert!(t2.contains("● Bash(cargo test)") && t2.contains("⎿ Running…") && t2.contains("2 tool calls"), "{t2}");

        // Esc closes it while it was the last thing clicked; after a click in the pane, Esc is the pane's
        app.mouse(press(frame.x + 3, frame.y + 3), screen);
        app.key(esc);
        assert!(app.run.is_some(), "Esc went to the agent");
        app.mouse(press(x, y), screen);
        app.key(esc);
        assert!(app.run.is_none());

        // × closes it too
        app.overlay = app.subagents_overlay(1);
        assert!(matches!(app.overlay, Overlay::None) && app.run.is_some(), "the pane menu opens it the same way");
        draw(&mut app);
        let close = (frame.right() - 4, frame.y);
        app.mouse(press(close.0, close.1), screen);
        assert!(app.run.is_none(), "× in the title closes it");

        // it belongs to its pane: the pane's going takes it along
        app.open_run(1, "a1".into());
        app.drop_pane(1, None);
        assert!(app.run.is_none());
    }

    #[test]
    fn the_section_resizes_by_its_seam_zooms_and_copies() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::backend::TestBackend;
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, sub_running(crate::hook::now()));
        app.spaces[0].tabs[0].panes.insert(1, pane);
        let screen = Rect::new(0, 0, 120, 40);
        let draw = |app: &mut App| {
            let mut term = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
            term.draw(|f| {
                crate::ui::frame(f, app);
            })
            .unwrap();
            let buf = term.backend().buffer().clone();
            (0..40).map(|y| (0..120).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>()
        };
        let at = |kind, x, y| MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE };
        app.open_run(1, "a1".into());
        let lines = draw(&mut app);
        let frame = app.view.hits.panes[0].rect;
        let panes = frame;
        let seam_at = |lines: &[String]| lines[frame.y as usize].chars().position(|c| c == '┬').unwrap() as u16;
        let seam = seam_at(&lines);

        // the seam drags like a pane's, and the width stays with the pane
        app.mouse(at(MouseEventKind::Down(MouseButton::Left), seam, frame.y + 5), screen);
        app.mouse(at(MouseEventKind::Drag(MouseButton::Left), seam - 10, frame.y + 5), screen);
        app.mouse(at(MouseEventKind::Up(MouseButton::Left), seam - 10, frame.y + 5), screen);
        let lines = draw(&mut app);
        assert_eq!(seam_at(&lines), seam - 10);
        assert_eq!(app.run_widths.get(&1), Some(&(frame.right() - (seam - 10))));
        assert_eq!(app.view.hits.panes[0].rect, panes, "the pane under it keeps its size");
        app.run = None;
        app.open_run(1, "a1".into());
        assert_eq!(seam_at(&draw(&mut app)), seam - 10, "reopened, it keeps the width it was given");
        // bounds: the pane keeps 20 columns, the section 12
        for (to, want) in [(frame.x, frame.x + 20), (frame.right() - 1, frame.right() - 12)] {
            let s = seam_at(&draw(&mut app));
            app.mouse(at(MouseEventKind::Down(MouseButton::Left), s, frame.y + 5), screen);
            app.mouse(at(MouseEventKind::Drag(MouseButton::Left), to, frame.y + 5), screen);
            app.mouse(at(MouseEventKind::Up(MouseButton::Left), to, frame.y + 5), screen);
            assert_eq!(seam_at(&draw(&mut app)), want);
        }

        // ⊡ takes the whole screen under the top bar; again, or Esc, gives it back
        let lines = draw(&mut app);
        let zoom = lines[frame.y as usize].chars().position(|c| c == '⊡').unwrap() as u16;
        app.mouse(at(MouseEventKind::Down(MouseButton::Left), zoom, frame.y), screen);
        app.mouse(at(MouseEventKind::Up(MouseButton::Left), zoom, frame.y), screen);
        let lines = draw(&mut app);
        assert!(lines[2].starts_with("┌─ claude · Explore") && lines[2].ends_with('┐') && lines[39].starts_with('└'), "{:?}", lines[2]);
        assert!(!lines.iter().any(|l| l.contains("needs you")), "the sidebar is under it");
        app.key(crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.run_zoom && app.run.is_some(), "Esc leaves the zoom, the section stays");
        assert!(draw(&mut app).iter().any(|l| l.contains("needs you")));

        // a drag over two lines copies them, as a pane's text does
        let lines = draw(&mut app);
        let row = lines.iter().position(|l| l.contains("✓ Read(")).unwrap() as u16;
        let col = lines[row as usize].chars().position(|c| c == '✓').unwrap() as u16;
        app.mouse(at(MouseEventKind::Down(MouseButton::Left), col, row), screen);
        app.mouse(at(MouseEventKind::Drag(MouseButton::Left), 118, row + 1), screen);
        app.mouse(at(MouseEventKind::Up(MouseButton::Left), 118, row + 1), screen);
        let mut term = ratatui::Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut fx = crate::ui::Effects::default();
        term.draw(|f| fx = crate::ui::frame(f, &mut app)).unwrap();
        assert_eq!(fx.toast.as_deref(), Some("copied"));
        assert!(fx.copy.as_deref().is_some_and(|t| t.contains("Read(")), "{:?}", fx.copy);
    }

    /// An idle agent whose subagent fell silent `ago` seconds ago, its last call ended by `end`: the agent's state, its
    /// mark, and the count of running subagents beside it (a faint count says none runs).
    fn mark_and_count(ago: u64, end: &str) -> (AgentState, String, Option<String>) {
        let at = crate::hook::now() - ago;
        let end = if end.is_empty() { String::new() } else { format!("{at}\ta1\t{end}\tt1\n") };
        let events = format!("{at}\ta1\tstart\tt1\tBash\tls\n{at}\t-\tturn\n{at}\t-\tend\tidle\n{end}");
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, Default::default());
        app.spaces[0].tabs[0].panes.insert(1, pane);
        let key = [Some((std::time::SystemTime::now(), 1)), None];
        let activity = Some(crate::hook::parse_activity(&events, &format!("a1\tExplore\tfind\t{at}\n")));
        app.apply_foregrounds(vec![Probed { id: 1, fg: None, hook: Some(AgentState::Idle), session: None, key, activity, free: false, cwd: None, mtimes: Vec::new() }]);
        app.tick_states();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        term.draw(|f| {
            crate::ui::frame(f, &mut app);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let row: Vec<_> = (0..40).map(|y| (0..app.cfg.sidebar_width).map(|x| &buf[(x, y)]).collect::<Vec<_>>()).find(|r| ["●", "○"].contains(&r[2].symbol())).unwrap();
        let count = row.iter().position(|c| c.symbol() == "◦" && c.fg == crate::render::Theme::dark().warn).map(|x| row[x + 1].symbol().to_string());
        (app.pane(1).unwrap().term.shown(), row[2].symbol().to_string(), count)
    }

    #[test]
    fn an_agents_mark_is_filled_while_its_count_shows_a_running_subagent() {
        assert_eq!(mark_and_count(120, "ok"), (AgentState::Working, "●".into(), Some("1".into())), "silent for two minutes after the turn ended");
        assert_eq!(mark_and_count(120, "fail"), (AgentState::Working, "●".into(), Some("1".into())), "a failed call ended no subagent");
    }

    #[test]
    fn an_agents_mark_and_count_end_together_once_its_subagent_is_lost() {
        use crate::hook::LOST;
        for end in ["ok", "fail"] {
            // a few seconds to spare: the clock moves on while the frame is drawn
            assert_eq!(mark_and_count(LOST - 5, end), (AgentState::Working, "●".into(), Some("1".into())), "{end}");
            assert_eq!(mark_and_count(LOST, end), (AgentState::Idle, "○".into(), None), "{end}");
        }
        assert_eq!(mark_and_count(2 * LOST, ""), (AgentState::Working, "●".into(), Some("1".into())), "a call in flight is work, however long");
    }

    #[test]
    fn a_working_agent_redraws_its_times_every_second() {
        let mut app = with_one_space();
        let pane = agent_pane(&app, 1, sub_running(crate::hook::now()));
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.tick_states();
        app.wait_tick = Instant::now() - Duration::from_secs(2);
        assert!(app.tick_states(), "a subagent row's time moves on");
        assert!(!app.tick_states(), "at most once a second");

        // the agent's own call is on no line, and the subagent finished long ago: nothing to count
        app.pane_mut(1).unwrap().activity.subs[0].stopped = Some(1);
        app.wait_tick = Instant::now() - Duration::from_secs(2);
        assert!(!app.tick_states(), "a call of the agent's own in flight draws no frame");
    }

    #[test]
    fn the_action_letters_do_what_they_say() {
        let mut app = with_one_space();
        let side = app.sidebar;
        app.key(alt('s'));
        assert_eq!(app.sidebar, !side, "⌥+S is the sidebar");

        let mut app = with_one_space();
        app.key(alt('w'));
        assert!(matches!(app.overlay, Overlay::Confirm(..)), "⌥+W asks before closing the pane");

        let mut app = with_one_space();
        app.key(alt('u'));
        assert!(app.toast.is_some() || matches!(app.overlay, Overlay::Confirm(..)), "⌥+U is the update");
    }

    #[test]
    fn every_close_and_every_delete_asks_and_names_what_it_would_take() {
        let mut app = with_one_space();
        app.spaces[0].tabs[0].name = Some("build".into());

        let named = |app: &mut App, what: Pending| match app.confirm_overlay(what) {
            Overlay::Confirm(c, _) => (c.title.clone(), c.about.clone(), c.body.clone()),
            _ => panic!("a close or a delete that does not ask"),
        };

        let (title, about, body) = named(&mut app, Pending::CloseTab(0));
        assert_eq!(title, "Close tab");
        assert_eq!(about, "build", "the tab is named by its name");
        assert!(body.contains("will close"), "{body:?}");

        let (_, about, _) = named(&mut app, Pending::CloseSpace(0));
        assert_eq!(about, "/", "the space by its folder");

        let (_, about, _) = named(&mut app, Pending::CloseGroup(PathBuf::from("/tmp/repo")));
        assert_eq!(about, "/tmp/repo", "the group by its folder");

        let (title, about, body) = named(&mut app, Pending::DeletePath(PathBuf::from("/tmp/a/b.txt")));
        assert_eq!(title, "Delete");
        assert_eq!(about, "/tmp/a/b.txt", "a path by its path");
        assert!(!body.contains("pane"), "a file is not a pane: {body:?}");

        // a tab with no pane in it still asks: the dialog is the rule, not a function of
        // the count. What a pane is called comes from `Pane::label`, the sidebar's own name
        // for it, which needs a pty and so is not built here.
        assert!(matches!(app.confirm_overlay(Pending::ClosePane), Overlay::Confirm(..)));
        assert!(matches!(app.confirm_overlay(Pending::CloseTab(1)), Overlay::Confirm(..)));
    }

    #[test]
    fn a_pane_that_was_a_command_goes_back_to_a_prompt_instead_of_closing_the_tab() {
        // The pane's own process is what the human sees leave. A shell leaving is the window
        // closing; an agent leaving is not.
        assert!(pane_was_a_command(&["claude".into(), "--resume".into(), "x".into()], "/bin/zsh"));
        assert!(pane_was_a_command(&["/opt/homebrew/bin/claude".into()], "/bin/zsh"));
        assert!(!pane_was_a_command(&["/bin/zsh".into()], "/bin/zsh"));
        assert!(!pane_was_a_command(&super::shell_argv(), &super::user_shell()), "the login shell a pane starts is still the shell");
        // the same shell named by a different path is still the shell
        assert!(!pane_was_a_command(&["zsh".into()], "/bin/zsh"));
        assert!(!pane_was_a_command(&[], "/bin/zsh"));
    }

    #[test]
    fn stopping_the_server_asks_in_red_and_only_enter_stops_it() {
        let mut app = with_one_space();
        app.screen = Rect::new(0, 0, 160, 30);
        app.overlay = app.run_action(Action::StopServer, &MenuCtx::Global);
        let Overlay::Confirm(c, Pending::StopServer) = &app.overlay else { panic!("it asks") };
        assert!(c.danger && c.body.starts_with("0 panes close, and what runs in them is killed. Start it again on "), "{}", c.body);
        let shown = screen(&mut app);
        assert!(shown.contains("[Enter] stop the server") && shown.contains("[Esc] cancel"), "{shown}");
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.overlay.is_open() && !app.stop_server, "cancel stops nothing");
        app.overlay = app.run_action(Action::StopServer, &MenuCtx::Global);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.stop_server, "confirming asks the daemon to stop");
    }

    #[test]
    fn about_shows_the_version_and_paths_and_copies_the_version() {
        let mut app = with_one_space();
        app.screen = Rect::new(0, 0, 160, 30);
        app.overlay = app.run_action(Action::About, &MenuCtx::Global);
        let shown = screen(&mut app);
        // a long path wraps under its column, so it is read with the frames and the space taken out
        let flat: String = shown.chars().filter(|c| !c.is_whitespace() && *c != '\u{2502}').collect();
        for want in [crate::version_line().as_str(), "This server", "running", "config.json", "daemon.log", "Website", "https://nerdterm.dev", "Licence", "MIT", "© 2026 Evgeniy Kovrov", "[Enter] copy version", "[w] open website", "[Esc] close"] {
            assert!(flat.contains(&want.replace(' ', "")), "{want}:\n{shown}");
        }
        let (x, y) = find_on_screen(&shown, "[Esc] close").unwrap();
        let down = crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::NONE };
        app.mouse(down, app.screen);
        assert!(!app.overlay.is_open() && !String::from_utf8_lossy(&app.to_client).contains("\x1b]52;"), "[Esc] close is clickable and copies nothing");
        // A window on another Mac is told the address: nothing opens where nobody sits.
        app.caps.bye = true;
        app.overlay = app.run_action(Action::About, &MenuCtx::Global);
        app.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert!(app.toast.as_deref().is_some_and(|t| t.contains("https://nerdterm.dev/")), "{:?}", app.toast);
        app.toast = None;
        app.overlay = app.run_action(Action::About, &MenuCtx::Global);
        let (x, y) = find_on_screen(&screen(&mut app), "[w] open website").unwrap();
        app.mouse(crossterm::event::MouseEvent { column: x, row: y, ..down }, app.screen);
        assert!(app.toast.as_deref().is_some_and(|t| t.contains("https://nerdterm.dev/")), "by mouse: {:?}", app.toast);
        app.caps.bye = false;
        app.overlay = app.run_action(Action::About, &MenuCtx::Global);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(String::from_utf8_lossy(&app.to_client).contains("\x1b]52;"), "the version goes to the clipboard");
        assert!(app.toast.as_deref().is_some_and(|t| t.starts_with("copied")));
    }

    #[test]
    fn disconnecting_everyone_asks_and_counts_only_the_unattached() {
        let mut app = with_one_space();
        let Overlay::Menu(menu, _) = app.global_menu((1, 1)) else { panic!("menu expected") };
        assert!(menu.items.iter().any(|i| i.label == "Disconnect everyone…"), "the menu offers it");
        let mut keep = Vec::new();
        for (n, want) in [(0, ""), (1, "This window and 1 connection that has not attached"), (2, "This window and 2 connections that have not attached")] {
            while app.waiting.lock().unwrap().len() < n {
                let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
                app.waiting.lock().unwrap().insert(n as u64 * 10 + keep.len() as u64, a);
                keep.push(b);
            }
            let Overlay::Confirm(c, Pending::DisconnectAll) = app.run_action(Action::DisconnectAll, &MenuCtx::Global) else { panic!("it asks") };
            assert_eq!(c.about, want);
            assert_eq!(c.body, "Disconnect everyone? This window closes too. Programs keep running.");
        }
        assert!(!app.disconnect_all, "asking does not act");
        app.perform(Pending::DisconnectAll);
        assert!(app.disconnect_all);
    }

    fn right_click(x: u16, y: u16) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right), column: x, row: y, modifiers: KeyModifiers::NONE }
    }

    #[test]
    fn right_click_on_a_sidebar_row_opens_that_panes_menu() {
        // A pane row under a space, and a "needs you" row, are the same hit list: one rect stands for both.
        let mut app = with_one_space();
        app.view.hits.sidebar_rows = vec![(Rect::new(0, 5, 20, 1), 7)];
        app.mouse(right_click(2, 5), app.screen);
        let Overlay::Menu(_, MenuCtx::Pane(id)) = app.overlay else { panic!("a pane menu expected") };
        assert_eq!(id, 7);
    }

    #[test]
    fn right_click_on_a_subagent_row_a_button_or_empty_sidebar_opens_nothing() {
        let mut app = with_one_space();
        app.view.hits.sidebar_subagent_rows = vec![(Rect::new(0, 6, 20, 1), 7, "a1".into())];
        app.view.hits.sidebar_subagents = vec![(Rect::new(0, 7, 3, 1), 7)];
        app.view.hits.sidebar_new = Some(Rect::new(0, 0, 3, 1));
        for (x, y) in [(2, 6), (1, 7), (1, 0), (50, 50)] {
            app.mouse(right_click(x, y), app.screen);
            assert!(matches!(app.overlay, Overlay::None), "({x}, {y})");
        }
    }

    #[test]
    fn right_click_on_the_menu_button_opens_the_global_menu() {
        let mut app = with_one_space();
        app.view.hits.sidebar_menu = Some(Rect::new(30, 0, 1, 1));
        app.mouse(right_click(30, 0), app.screen);
        assert!(matches!(app.overlay, Overlay::Menu(_, MenuCtx::Global)));
    }

    /// One row per item as the menu draws it: greyed rows start with `~`, keys follow the label, a separator is `—`.
    fn rows(o: Overlay) -> Vec<String> {
        let Overlay::Menu(menu, _) = o else { panic!("a menu expected") };
        menu.items
            .iter()
            .map(|i| match (i.label.is_empty(), i.enabled) {
                (true, _) => "—".to_string(),
                (false, on) => format!("{}{}{}", if on { "" } else { "~" }, i.label, if i.key.is_empty() { String::new() } else { format!(" [{}]", i.key) }),
            })
            .collect()
    }

    fn strings(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_running_server_drops_a_removed_plugin_and_takes_back_one_turned_on() {
        crate::session::tests::with_temp_state_dir("plugins-sync", || {
            let root = crate::paths::state_root();
            let local = root.join("plugins/loc");
            std::fs::create_dir_all(&local).unwrap();
            std::fs::write(local.join("plugin.json"), serde_json::json!({ "name": "loc", "title": "L", "agent": { "names": ["loc"] } }).to_string()).unwrap();
            crate::agents::reload();
            let mut app = with_one_space();
            let loaded = |n: &str| crate::agents::get(n).is_some();
            crate::install::place(crate::install::stage_add(&plugin_repo("plug").to_string_lossy(), None, true).unwrap()).unwrap();
            app.reload_plugins_if_changed();
            assert!(loaded("plug") && loaded("loc"));

            crate::install::turn("loc", false, "off").unwrap();
            app.reload_plugins_if_changed();
            assert!(!loaded("loc"));
            crate::install::turn("loc", true, "").unwrap();
            app.reload_plugins_if_changed();
            assert!(loaded("loc"), "a plugin put there by hand is back once turned on");

            crate::install::remove("plug", false).unwrap();
            app.reload_plugins_if_changed();
            assert!(!loaded("plug"), "a removed slot plugin is gone, so nothing starts it again");
            std::fs::create_dir_all(root.join("plugins/dropped")).unwrap();
            std::fs::write(root.join("plugins/dropped/plugin.json"), serde_json::json!({ "name": "dropped", "title": "D", "agent": { "names": ["dropped"] } }).to_string()).unwrap();
            crate::install::turn("loc", false, "off").unwrap();
            app.reload_plugins_if_changed();
            assert!(!loaded("dropped"), "a folder that appeared on its own waits for Reload plugins");
            crate::install::turn("dropped", false, "off").unwrap();
            app.reload_plugins_if_changed();
            crate::install::turn("dropped", true, "").unwrap();
            app.reload_plugins_if_changed();
            assert!(!loaded("dropped"), "nor does turning it off and on load it");
            crate::agents::reload();
        });
    }

    #[test]
    fn a_pane_s_panel_never_shows_what_another_pane_s_opening_left_and_a_global_one_keeps_its_content() {
        crate::session::tests::with_temp_state_dir("panel-forget", || {
            let dir = crate::paths::state_root().join("plugins/lister");
            std::fs::create_dir_all(&dir).unwrap();
            let m = serde_json::json!({
                "name": "lister", "title": "L", "exec": { "command": "sh", "args": ["x.sh"] }, "events": ["panel_opened"],
                "panels": [{ "id": "here", "title": "Here", "where": "pane" }, { "id": "all", "title": "All", "where": "global" }]
            });
            std::fs::write(dir.join("plugin.json"), m.to_string()).unwrap();
            crate::agents::reload();
            let mut app = with_one_space();
            let decl = crate::slots::Decl::of(&crate::agents::get("lister").unwrap());
            let src: crate::slots::Src = (true, "lister".into());
            for id in ["here", "all"] {
                let panel = serde_json::json!({ "Panel": { "id": id, "kind": "list", "title": "Old", "items": [{ "id": "x", "label": "from before" }] } });
                app.plugins.slots.ingest(&decl, serde_json::from_value(panel).unwrap()).unwrap();
            }
            app.plugins.slots.apply();
            assert!(app.plugins.slots.panel(&src, "here").is_some() && app.plugins.slots.panel(&src, "all").is_some(), "both were sent ahead");
            app.run_action(Action::Panel(crate::plugins::menu_number("lister", "here").unwrap()), &MenuCtx::Pane(1));
            assert!(app.plugins.slots.panel(&src, "here").is_none(), "opened from a pane, the last pane's list is gone until the plugin answers");
            app.run_action(Action::Panel(crate::plugins::menu_number("lister", "all").unwrap()), &MenuCtx::Global);
            assert!(app.plugins.slots.panel(&src, "all").is_some(), "a global panel keeps what the plugin sent ahead");
            crate::agents::reload();
        });
    }

    #[test]
    fn a_folder_put_in_by_hand_waits_for_reload_and_enter_on_its_row_loads_it() {
        crate::session::tests::with_temp_state_dir("plugins-waits", || {
            let mut app = with_one_space();
            // Started before the folder appears: the first start would let in what it finds.
            crate::agents::reload();
            let dir = crate::paths::state_root().join("plugins/hand");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("plugin.json"), serde_json::json!({ "name": "hand", "title": "H", "agent": { "names": ["hand"] } }).to_string()).unwrap();
            app.reload_plugins_if_changed();
            let text = |app: &mut App| {
                let Overlay::Plugins(w) = app.run_action(Action::Plugins, &MenuCtx::Global) else { panic!("it opens") };
                let mut buf = ratatui::buffer::Buffer::empty(app.screen);
                w.draw(&mut buf, app.screen, &crate::render::Theme::dark());
                (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect::<String>()
            };
            let before = text(&mut app);
            assert!(before.lines().any(|l| l.contains("hand ") && l.contains("by hand") && l.contains("waits for Reload")), "{before}");
            let Overlay::Plugins(w) = app.run_action(Action::Plugins, &MenuCtx::Global) else { panic!("it opens") };
            app.overlay = app.plugins_outcome(w, crate::plugin_list::Out::Act("hand".into(), crate::plugin_list::Act::Reload));
            assert!(matches!(app.overlay, Overlay::Plugins(_)), "the window stays");
            assert!(crate::agents::get("hand").is_some(), "Enter loaded it");
            let after = text(&mut app);
            assert!(!after.contains("waits for Reload"), "{after}");
            crate::agents::reload();
        });
    }

    #[test]
    fn reload_from_a_window_inside_a_pane_lets_no_folder_in() {
        crate::session::tests::with_temp_state_dir("plugins-inside", || {
            let mut app = with_one_space();
            crate::agents::reload();
            let dir = crate::paths::state_root().join("plugins/hand");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("plugin.json"), serde_json::json!({ "name": "hand", "title": "H", "agent": { "names": ["hand"] } }).to_string()).unwrap();
            app.client_inside = true;
            app.run_action(Action::ReloadConfig, &MenuCtx::Global);
            assert!(crate::agents::get("hand").is_none(), "an agent's window cannot let its own folder in");
            assert_eq!(app.notice.as_deref(), Some("Not from a window inside a pane: open nerd from your terminal to load a plugin put in by hand."));
            app.client_inside = false;
            app.run_action(Action::ReloadConfig, &MenuCtx::Global);
            assert!(crate::agents::get("hand").is_some(), "the owner's Reload does");
            crate::agents::reload();
        });
    }

    #[test]
    fn the_plugins_window_lists_each_plugin_and_its_menu_acts_on_it() {
        crate::session::tests::with_temp_state_dir("plugins-window", || {
            let mut app = with_one_space();
            crate::install::place(crate::install::stage_add(&plugin_repo("plug").to_string_lossy(), None, true).unwrap()).unwrap();
            let Overlay::Plugins(w) = app.run_action(Action::Plugins, &MenuCtx::Global) else { panic!("it opens") };
            let mut buf = ratatui::buffer::Buffer::empty(app.screen);
            w.draw(&mut buf, app.screen, &crate::render::Theme::dark());
            let text: String = (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect();
            assert!(text.contains("One plugin is installed; the catalog was never fetched."), "{text}");
            assert!(text.contains("Add from GitHub…"), "{text}");
            let row = text.lines().find(|l| l.contains("plug ")).unwrap_or_default();
            assert!(row.contains("1.0.0") && row.contains("only shows things") && row.contains("not in catalog") && row.contains("not started"), "{row}");

            assert_eq!(rows(app.plugin_menu("plug", (1, 1))), ["Update plug…", "Show plug's log", "—", "Turn plug off", "—", "Remove plug…"]);
            app.run_action(Action::PluginOff, &MenuCtx::Plugin("plug".into()));
            assert!(crate::install::read_off().unwrap().contains_key("plug"));
            assert_eq!(rows(app.plugin_menu("plug", (1, 1)))[3], "Turn plug on");
            app.run_action(Action::PluginOn, &MenuCtx::Plugin("plug".into()));
            assert!(crate::install::read_off().unwrap().is_empty());

            let Overlay::Confirm(_, what) = app.run_action(Action::PluginRemove, &MenuCtx::Plugin("plug".into())) else { panic!("remove asks") };
            app.perform(what);
            assert!(!crate::paths::state_root().join("plugins/plug").exists(), "{:?}", app.notice);
            assert!(crate::install::read_lock().unwrap().is_empty());
        });
    }

    #[test]
    fn the_main_menu_follows_its_anatomy_inside_and_outside_tmux() {
        let mut app = with_one_space();
        let plain = [
            "New space…", "New tab [⌥+C]", "Search… [⌥+O]", "—",
            "Show file tree [⌥+T]", "Collapse sidebar [⌥+S]", "—",
            "Settings… [⌥+,]", "Keys and mouse… [⌥+K]", "Plugins…", "Reload plugins and agents", "—",
            "Messages…", "Routes map…", "Rename this server…", "Servers…", "Session history…", "—",
            "About nerd…", "Update… [⌥+U]", "Check for a new release…", "Export logs…", "—",
            "Detach… [⌥+Q]", "Disconnect everyone…", "Stop this server…",
        ];
        assert_eq!(rows(app.global_menu((1, 1))), plain);
        app.caps.mux = true;
        let mut inside = strings(&plain);
        inside.insert(17, "Open outside tmux…".into());
        assert_eq!(rows(app.global_menu((1, 1))), inside, "last in its group");
    }

    #[test]
    fn the_plugins_window_stays_open_a_click_chooses_a_row_and_its_buttons_act_on_it() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        crate::session::tests::with_temp_state_dir("plugins-window-stays", || {
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 160, 30);
            crate::install::place(crate::install::stage_add(&plugin_repo("plug").to_string_lossy(), None, true).unwrap()).unwrap();
            app.overlay = app.run_action(Action::Plugins, &MenuCtx::Global);
            let click = |x: u16, y: u16| MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::NONE };
            let s = screen(&mut app);
            let y = s.lines().position(|l| l.contains("plug ") && l.contains("only shows things")).expect("its row");
            let x = s.lines().nth(y).and_then(|l| l.chars().collect::<String>().find("plug ").map(|b| l[..b].chars().count())).expect("its column");
            app.mouse(click(x as u16 + 1, y as u16), app.screen);
            assert!(matches!(app.overlay, Overlay::Plugins(_)), "a click only chooses");
            let s = screen(&mut app);
            assert!(s.contains("[Enter] turn off") && s.contains("[u] update…") && s.contains("[l] show log") && s.contains("[d] remove…") && s.contains("[Esc] close"), "{s}");

            let off = app.view.dialog.panel.buttons[0];
            app.mouse(click(off.x + 1, off.y), app.screen);
            assert!(crate::install::read_off().unwrap().contains_key("plug"));
            assert!(matches!(app.overlay, Overlay::Plugins(_)), "turned off in place");
            let s = screen(&mut app);
            assert!(s.contains("[Enter] turn on"), "the same row is still chosen: {s}");
            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
            assert!(crate::install::read_off().unwrap().is_empty());

            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
            assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::RemovePlugin(_))), "remove asks");
            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
            assert!(!crate::paths::state_root().join("plugins/plug").exists(), "{:?}", app.notice);
            assert!(matches!(app.overlay, Overlay::Plugins(_)), "back to the window once answered");
            assert!(app.plugins_back.is_none());
        });
    }

    #[test]
    fn the_plugins_window_fetches_in_place_asks_over_itself_and_says_why_it_failed_with_no_tab() {
        crate::session::tests::with_temp_state_dir("plugins-in-place", || {
            let press = |app: &mut App, code| app.key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE));
            let corners = |s: &str| -> Vec<(usize, usize)> { s.lines().enumerate().flat_map(|(y, l)| l.chars().enumerate().filter(|(_, c)| "╭╯┌┘".contains(*c)).map(move |(x, _)| (x, y))).collect() };
            let mut app = with_one_space();
            app.screen = Rect::new(0, 0, 160, 30);
            let tabs = app.spaces[0].tabs.len();
            // Installed from an https address, as the window would: a local folder never reaches the window.
            staged_by_a_pane("plug");
            app.ask_staged_plugin();
            click_yes(&mut app);
            let root = crate::paths::state_root();
            assert!(root.join("plugins/plug").is_dir(), "{:?}", app.notice);
            app.overlay = app.plugins_overlay_at("plug");
            app.toast = None;
            let before = corners(&screen(&mut app));
            let exited = |app: &mut App| {
                let id = app.plugin_job.as_ref().expect("a fetch runs").exec;
                app.exec_note(crate::broker::ExecNote::Exited { id, how: None });
            };

            press(&mut app, KeyCode::Char('u'));
            let s = screen(&mut app);
            assert!(matches!(app.overlay, Overlay::Plugins(_)) && app.spaces[0].tabs.len() == tabs, "no tab");
            assert!(s.contains("updating…") && s.contains("Updating plug: fetching with git…") && s.contains("[Enter] cancel"), "{s}");
            assert_eq!(corners(&s), before, "the window keeps its size");

            // What the hidden fetch leaves: a newer release staged, and a ready.json.
            let repo = plugin_repo("plug");
            std::fs::write(repo.join("p.sh"), "exit 1\n").unwrap();
            let manifest = std::fs::read_to_string(repo.join("plugin.json")).unwrap().replace("1.0.0", "1.1.0");
            std::fs::write(repo.join("plugin.json"), manifest).unwrap();
            for args in [&["commit", "-qam", "two"][..], &["tag", "v1.1.0"]] {
                assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap().status.success());
            }
            let staged = root.join("plugin-staging/7-1");
            std::fs::create_dir_all(&staged).unwrap();
            let clone = std::process::Command::new("git").args(["clone", "-q", "--branch", "v1.1.0"]).arg(&repo).arg(staged.join("repo")).output().unwrap();
            assert!(clone.status.success());
            std::fs::write(staged.join("ready.json"), serde_json::json!({ "op": "update", "source": "https://github.com/me/plug.git", "tag": "v1.1.0" }).to_string()).unwrap();
            exited(&mut app);
            let Overlay::Confirm(c, Pending::PluginReady(..)) = &app.overlay else { panic!("the question opens at once: {:?}", app.notice) };
            let lines = c.body_lines(100).join("\n");
            assert!(lines.contains("release v1.1.0") && lines.contains("New commits:") && lines.contains("two"), "{lines}");
            assert!(app.plugin_job.is_none() && app.plugins_back.as_deref() == Some("plug"));
            click_yes(&mut app);
            assert_eq!(crate::install::read_lock().unwrap()[0].tag.as_deref(), Some("v1.1.0"), "{:?}", app.notice);
            let s = screen(&mut app);
            assert!(matches!(app.overlay, Overlay::Plugins(_)) && s.contains("[u] update…") && s.contains("1.1.0"), "back, the same row chosen: {s}");

            press(&mut app, KeyCode::Char('u'));
            let log = crate::install::fetch_log();
            std::fs::write(&log, "fatal: unable to access 'https://github.com/me/plug.git/': Could not resolve host: example.com\nnerd: git clone: fatal: unable to access 'https://github.com/me/plug.git/': Could not resolve host: example.com\n").unwrap();
            exited(&mut app);
            let s = screen(&mut app);
            assert!(s.contains("update failed") && s.contains("Update failed: git could not reach GitHub; is the network") && s.contains("[l] show log"), "{s}");
            assert!(matches!(app.overlay, Overlay::Plugins(_)) && app.spaces[0].tabs.len() == tabs);

            press(&mut app, KeyCode::Char('u'));
            std::fs::write(&log, "plug is up to date.\n").unwrap();
            exited(&mut app);
            let s = screen(&mut app);
            assert!(s.contains("Nothing newer: plug is up to date.") && matches!(app.overlay, Overlay::Plugins(_)), "said in the window, not asked: {s}");

            press(&mut app, KeyCode::Char('u'));
            press(&mut app, KeyCode::Enter);
            assert!(app.plugin_job.is_none() && matches!(app.overlay, Overlay::Plugins(_)), "cancelled in place");

            press(&mut app, KeyCode::Up);
            press(&mut app, KeyCode::Enter);
            assert!(screen(&mut app).contains("Refreshing the catalog: fetching with git…") && app.spaces[0].tabs.len() == tabs);
            std::fs::write(&log, "Catalog fetched: 0 plugins.\n").unwrap();
            exited(&mut app);
            assert!(screen(&mut app).contains("Catalog fetched: 0 plugins."));

            press(&mut app, KeyCode::Up);
            press(&mut app, KeyCode::Enter);
            assert!(matches!(app.overlay, Overlay::Prompt(_, Ask::PluginAddress)), "the address prompt stays");
            for ch in "https://github.com/me/new.git".chars() {
                press(&mut app, KeyCode::Char(ch));
            }
            press(&mut app, KeyCode::Enter);
            let s = screen(&mut app);
            assert!(matches!(app.overlay, Overlay::Plugins(_)) && s.contains("Adding github.com/me/new: fetching with git…") && app.spaces[0].tabs.len() == tabs, "{s}");
            std::fs::write(&log, "nerd: git clone: fatal: could not read Username for 'https://github.com': terminal prompts disabled\n").unwrap();
            exited(&mut app);
            let s = screen(&mut app);
            assert!(s.contains("GitHub has no public repository at that address"), "{s}");
            press(&mut app, KeyCode::Esc);
            assert!(app.plugin_job.is_none(), "what it said was read");
        });
    }

    #[test]
    fn the_main_menu_gives_plugins_their_own_group_and_none_when_there_are_none() {
        crate::session::tests::with_temp_state_dir("main-menu-plugin", || {
            let app = with_one_space();
            assert!(!rows(app.global_menu((1, 1))).contains(&"Global thing".to_string()));
            let dir = crate::paths::state_root().join("plugins/mainplug");
            std::fs::create_dir_all(&dir).unwrap();
            let m = serde_json::json!({
                "name": "mainplug", "title": "M", "exec": { "command": "sh", "args": ["x.sh"] },
                "commands": [{ "id": "g", "title": "Global thing", "where": "global" }], "events": ["command"]
            });
            std::fs::write(dir.join("plugin.json"), m.to_string()).unwrap();
            crate::agents::reload();
            let r = rows(app.global_menu((1, 1)));
            let at = r.iter().position(|x| x == "Global thing").unwrap();
            assert_eq!((r[at - 2].as_str(), r[at - 1].as_str(), r[at + 1].as_str(), r[at + 2].as_str()), ("Export logs…", "—", "—", "Detach… [⌥+Q]"));
            std::fs::remove_dir_all(&dir).unwrap();
            crate::agents::reload();
        });
    }

    #[test]
    fn the_tab_menu_starts_a_tab_in_the_tabs_space_and_names_what_it_closes() {
        let app = with_one_space();
        assert_eq!(rows(app.tab_menu(0, (1, 1))), ["New tab [⌥+C]", "—", "Isolation for new panes…", "—", "Rename tab…", "Close tab…"]);
    }

    #[test]
    fn the_pane_menu_follows_its_anatomy_for_each_state() {
        // An empty home: no agent's hook is installed, so Claude Code's pane notes it.
        crate::config::tests::with_temp_home(|| {
            let mut app = with_one_space();
            let (p1, p2, p3) = (agent_pane(&app, 1, Default::default()), agent_pane(&app, 2, sub_running(1)), agent_pane(&app, 3, Default::default()));
            app.spaces[0].tabs[0].panes.insert(1, p1);
            app.spaces[0].tabs[1].layout.split(Dir::Horizontal, 3);
            app.spaces[0].tabs[1].panes.insert(2, p2);
            app.spaces[0].tabs[1].panes.insert(3, p3);
            let head = ["Split right [⌥+\\]", "Split down [⌥+-]", "—"];
            let mut one = strings(&head);
            let mail = ["~Send message…", "Show inbox…", "Who can write here…", "Where it can write…", "~Install the hook for exact delivery", "—", "Isolation…", "—"];
            one.extend(strings(&["~Full screen [⌥+Z]", "Search in pane [⌥+/]", "~Subagents…", "~Review changes…", "—"]));
            one.extend(strings(&mail));
            one.extend(strings(&["Rename pane…", "Close pane… [⌥+W]"]));
            assert_eq!(rows(app.pane_menu(1, (1, 1))), one, "one pane, an agent without subagents");
            let mut two = strings(&head);
            two.extend(strings(&["Full screen [⌥+Z]", "Search in pane [⌥+/]", "Subagents…", "~Review changes…", "—"]));
            two.extend(strings(&mail));
            two.extend(strings(&["Rename pane…", "Close pane… [⌥+W]"]));
            assert_eq!(rows(app.pane_menu(2, (1, 1))), two, "two panes, subagents running");
            app.spaces[0].tabs[1].layout.toggle_zoom();
            assert!(rows(app.pane_menu(2, (1, 1))).contains(&"Leave full screen [⌥+Z]".to_string()));
            app.spaces[0].tabs[1].panes.get_mut(&3).unwrap().agent = None;
            let none = rows(app.pane_menu(3, (1, 1)));
            assert!(none.iter().all(|r| !r.contains("Subagents")), "no agent, no item: {none:?}");
        });
    }

    #[test]
    fn the_space_menu_follows_its_anatomy_for_each_kind_of_folder() {
        let base = std::env::temp_dir().join(format!("nerd-space-menu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (plain, main, linked, other) = (base.join("plain"), base.join("main"), base.join("linked"), base.join("other"));
        for d in [&plain, &main, &linked, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::create_dir(main.join(".git")).unwrap();
        std::fs::write(linked.join(".git"), "gitdir: x").unwrap();
        let mut app = App::new(Config::default());
        for (i, d) in [&plain, &main, &linked, &other].into_iter().enumerate() {
            app.spaces.push(Space { name: None, cwd: d.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
            app.view.hits.sidebar_spaces.push((Rect::new(0, i as u16, 10, 1), i));
        }
        let menu = |app: &App, i| rows(app.space_menu(i, (1, 1)).unwrap());
        assert_eq!(menu(&app, 0), ["New tab in this space", "—", "Isolation for new panes…", "—", "Rename space…", "~Move up", "Move down", "—", "Close space…"], "top of the list, outside git");
        assert_eq!(
            menu(&app, 1),
            ["New tab in this space", "—", "New worktree…", "Open worktree…", "—", "Isolation for new panes…", "—", "Rename space…", "Move up", "Move down", "—", "Close space…"],
            "a main checkout alone"
        );
        assert_eq!(
            menu(&app, 2),
            ["New tab in this space", "—", "Isolation for new panes…", "—", "Rename space…", "Move up", "Move down", "—", "Close space…", "Delete worktree checkout…"],
            "a linked worktree"
        );
        let key = base.join("common");
        for i in [1, 2] {
            app.repos.insert(app.spaces[i].cwd.clone(), Repo { key: Some(key.clone()), main: i == 1, branch: None });
        }
        assert_eq!(
            menu(&app, 1),
            ["New tab in this space", "—", "New worktree…", "Open worktree…", "Collapse group", "—", "Isolation for new panes…", "—", "Rename space…", "Move up", "Move down", "—", "Close space…", "Close group…"],
            "a group"
        );
        app.collapsed_groups.insert(key);
        assert!(menu(&app, 1).contains(&"Expand group".to_string()));
        assert_eq!(menu(&app, 3).iter().filter(|r| r.starts_with('~')).collect::<Vec<_>>(), ["~Move down"], "bottom of the list");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_new_tab_from_the_space_menu_is_started_in_that_space() {
        let mut app = with_one_space();
        app.spaces.push(Space { name: None, cwd: std::env::temp_dir(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        app.run_action(Action::NewTab, &MenuCtx::Space(1));
        // No broker in a unit test: the launch is tried and refused, and only the named space could have grown.
        assert!(app.notice.as_deref().is_some_and(|n| n.starts_with("failed to launch")), "{:?}", app.notice);
        assert_eq!((app.active, app.spaces[0].tabs.len()), (0, 2), "the active space is untouched");
    }

    #[test]
    fn the_tree_menu_follows_its_anatomy_for_each_state() {
        let (mut app, dir) = tree_on("tree-menu", &[("a.txt", "x")]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        app.cfg.preview = true;
        app.cfg.tree_hidden = false;
        app.toggle_tree();
        let menu = |app: &App, path: &std::path::Path| rows(app.tree_menu(path.to_path_buf(), path.is_dir(), (1, 1)));
        let file = ["Open in editor [⌥+E]", "Open in its app [⌥+J]", "Insert path into pane [⌥+I]", "Copy path [⌥+Y]"];
        let folder = ["Go to this folder in the pane [⌥+D]", "Open as a space [⌥+P]", "Make it the root [⌥+=]", "New file or folder… [⌥+A]", "Open in Finder [⌥+J]", "Copy path [⌥+Y]"];
        let on = ["Full screen [z]", "Fold file tree", "~Next view [v]", "Wrap long lines [w]"];
        let off = ["~Full screen [z]", "~Fold file tree", "~Next view [v]", "~Wrap long lines [w]"];
        let expect = |what: &[&str], view: &str, shape: &str, hidden: &str, zoom: &[&str]| -> Vec<String> {
            let mut v = strings(what);
            v.extend(strings(&["—", view, hidden, "Filter names…", "Search contents… [⌥+G]", shape, "—", "Root one level up [⌫]", "Reload [⌥+R]", "—"]));
            v.extend(strings(zoom));
            v.extend(strings(&["—", "Rename… [⌥+L]", "Delete… [⌥+X]", "—", "Close file tree [⌥+T]"]));
            v
        };
        let show = "Show hidden files [⌥+H]";
        assert_eq!(menu(&app, &dir.join("a.txt")), expect(&file, "Show changes", "~Changes as a list", show, &on), "a file, preview on");
        assert_eq!(menu(&app, &dir.join("sub")), expect(&folder, "Show changes", "~Changes as a list", show, &on), "a folder");
        app.cfg.preview = false;
        assert_eq!(menu(&app, &dir.join("a.txt")), expect(&file, "Show changes", "~Changes as a list", show, &off), "preview off greys both");
        app.tree_mut().unwrap().toggle_hidden();
        app.tree_mut().unwrap().set_view(crate::tree::View::Changes);
        assert_eq!(menu(&app, &dir.join("a.txt")), expect(&file, "Show files", "Changes as a list", "Hide hidden files [⌥+H]", &off), "changes view");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tree_hidden_read_from_config_reaches_an_open_tree_once() {
        crate::config::tests::with_temp_home(|| {
            let path = crate::paths::config_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{}").unwrap();
            let (mut app, dir) = tree_on("tree-hidden-live", &[(".dot", "x"), ("a.txt", "x")]);
            app.spaces.push(Space { name: None, cwd: dir.clone(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
            app.active = 1;
            app.toggle_tree();
            app.active = 0;
            app.toggle_tree();
            assert!(screen(&mut app).contains(".dot"));
            std::fs::write(&path, r#"{"tree_hidden": false}"#).unwrap();
            app.reload_cfg();
            assert!(!screen(&mut app).contains(".dot"), "the changed value reaches the open tree");
            assert!(app.spaces[1].files.tree.as_ref().is_some_and(|t| !t.hidden()), "and a hidden space's tree too");
            app.run_action(Action::TreeHidden, &MenuCtx::Tree(dir.join("a.txt")));
            assert!(screen(&mut app).contains(".dot"));
            std::fs::write(&path, r#"{"tree_hidden": false, "pane_gap": 2}"#).unwrap();
            app.reload_cfg();
            assert!(screen(&mut app).contains(".dot"), "an unrelated change leaves the switch alone");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn search_outside_a_tree_skips_dot_entries_and_inside_one_follows_the_tree() {
        let found = |app: &App| find(app).of(crate::find::Group::Files).iter().any(|h| h.name == ".dot-needle");
        for on in [true, false] {
            let (mut app, dir) = tree_on("search-dot", &[(".dot-needle", "x"), ("a.txt", "x")]);
            app.cfg.tree_hidden = on;
            search_for(&mut app, "dot-needle");
            assert!(!found(&app), "tree closed, tree_hidden {on}");
            app.overlay = Overlay::None;
            app.cfg.tree_hidden = true;
            app.toggle_tree();
            search_for(&mut app, "dot-needle");
            assert!(found(&app), "tree open with hidden files shown");
            app.overlay = Overlay::None;
            app.run_action(Action::TreeHidden, &MenuCtx::Tree(dir.join("a.txt")));
            search_for(&mut app, "dot-needle");
            assert!(!found(&app), "tree open with hidden files switched off");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_tree_opens_with_hidden_files_as_tree_hidden_says() {
        let (mut only, dot_dir) = tree_on("tree-hidden-only", &[(".first", "x"), (".second", "x")]);
        only.toggle_tree();
        let t = only.tree().unwrap();
        assert_eq!(t.selected_path().map(|p| p.file_name().unwrap().to_owned()), Some(".first".into()), "the cursor is on the first dot entry, not ../");
        let _ = std::fs::remove_dir_all(&dot_dir);
        let (mut app, dir) = tree_on("tree-hidden-cfg", &[(".dot", "x"), ("a.txt", "x")]);
        let label = |app: &App| rows(app.tree_menu(dir.join("a.txt"), false, (1, 1))).into_iter().find(|r| r.contains("hidden files")).unwrap();
        assert!(app.cfg.tree_hidden, "the default shows them");
        app.toggle_tree();
        assert!(screen(&mut app).contains(".dot"));
        assert_eq!(label(&app), "Hide hidden files [⌥+H]");
        app.run_action(Action::TreeHidden, &MenuCtx::Tree(dir.join("a.txt")));
        assert!(!screen(&mut app).contains(".dot"), "the switch hides them");
        assert_eq!(label(&app), "Show hidden files [⌥+H]");
        app.toggle_tree();
        app.toggle_tree();
        assert!(screen(&mut app).contains(".dot"), "a tree opened again starts from the config");
        app.cfg.tree_hidden = false;
        app.toggle_tree();
        app.toggle_tree();
        assert!(!screen(&mut app).contains(".dot"));
        assert_eq!(label(&app), "Show hidden files [⌥+H]");
        app.run_action(Action::TreeHidden, &MenuCtx::Tree(dir.join("a.txt")));
        assert!(screen(&mut app).contains(".dot"), "and the switch shows them");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tree_menu_reaches_hidden_reload_and_root() {
        let (mut app, dir) = tree_on("tree-menu-act", &[]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        app.cfg.tree_hidden = false;
        app.toggle_tree();
        let ctx = MenuCtx::Tree(dir.join("sub"));
        app.run_action(Action::TreeHidden, &ctx);
        assert!(app.tree().unwrap().hidden());
        std::fs::write(dir.join("new.txt"), "x").unwrap();
        app.run_action(Action::TreeReload, &ctx);
        assert!(screen(&mut app).contains("new.txt"), "reread from disk");
        app.run_action(Action::TreeRoot, &ctx);
        assert!(!screen(&mut app).contains("new.txt"), "the empty folder is the root now");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pane_menu_has_no_file_tree_item() {
        // It opens at the space's folder, not the pane's: it stays in the global menu and its key.
        let app = with_one_space();
        let Overlay::Menu(menu, _) = app.pane_menu(1, (1, 1)) else { panic!("a pane menu expected") };
        assert!(menu.items.iter().all(|i| !i.label.contains("file tree")));
    }

    #[test]
    fn the_pane_menu_enables_full_screen_only_when_its_own_tab_is_split() {
        let mut app = with_one_space();
        // tab 0 (active) keeps its one pane; tab 1 gets a second one, but stays the inactive tab.
        let (p1, p2, p3) = (agent_pane(&app, 1, Default::default()), agent_pane(&app, 2, Default::default()), agent_pane(&app, 3, Default::default()));
        app.spaces[0].tabs[0].panes.insert(1, p1);
        app.spaces[0].tabs[1].layout.split(Dir::Horizontal, 3);
        app.spaces[0].tabs[1].panes.insert(2, p2);
        app.spaces[0].tabs[1].panes.insert(3, p3);
        app.spaces[0].active_tab = 0;

        let has_zoom = |app: &App, id| {
            let Overlay::Menu(menu, _) = app.pane_menu(id, (1, 1)) else { panic!("a pane menu expected") };
            menu.items.iter().any(|i| i.label == "Full screen" && i.enabled)
        };
        assert!(!has_zoom(&app, 1), "the only pane in its tab has nothing to fill the screen with");
        assert!(has_zoom(&app, 2), "its tab has two panes, even though another tab is active");
        assert!(has_zoom(&app, 3));
    }

    #[test]
    fn a_report_is_picked_by_period_and_saved_in_the_state_root() {
        crate::session::tests::with_temp_state_dir("report-menu", || {
            let mut app = with_one_space();
            let Overlay::Picker(picker, Pick::Report) = app.run_action(Action::Report, &MenuCtx::Global) else { panic!("a picker") };
            assert_eq!(picker.title, "Export logs");
            let Overlay::Confirm(c, Pending::ShowInFinder(path)) = app.picked(1, Pick::Report) else { panic!("it says where") };
            assert!(c.body.contains("nerd-report-") && c.body.ends_with(". Nothing was sent.") && path.exists(), "{}", c.body);
            assert_eq!(c.title, "Logs exported");
            app.caps.bye = true;
            assert!(matches!(app.picked(0, Pick::Report), Overlay::Confirm(_, Pending::Dismiss)), "a window from another Mac gets no Finder");
            let saved: Vec<_> = std::fs::read_dir(crate::paths::state_root().join("reports")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("nerd-report-")).collect();
            assert!(!saved.is_empty());
            assert!(app.notice.is_none());
        });
    }

    #[test]
    fn detaching_asks_first() {
        let mut app = with_one_space();
        app.key(alt('q'));
        assert!(app.quit.is_none(), "one key must not detach on its own");
        assert!(matches!(app.overlay, Overlay::Confirm(_, Pending::Detach)), "it asks");
    }

    #[test]
    fn from_the_tab_bar_shift_option_and_an_arrow_reaches_the_areas_beside_it() {
        let mut app = with_one_space();
        app.spaces[0].files.tree = Some(crate::tree::Tree::new(PathBuf::from("/"), false));
        app.view.tree_rect = Some(Rect::new(80, 1, 40, 30));

        app.focus = Focus::Tabs;
        app.key(shift_alt(KeyCode::Left));
        assert_eq!(app.focus, Focus::Sidebar, "left of the tab bar is the sidebar");

        app.focus = Focus::Tabs;
        app.key(shift_alt(KeyCode::Right));
        assert_eq!(app.focus, Focus::Tree, "right of it is the tree, when the tree is open");

        // and it never switches tabs: that is what a bare arrow does there
        app.focus = Focus::Tabs;
        app.space_mut().unwrap().active_tab = 1;
        app.key(shift_alt(KeyCode::Left));
        assert_eq!(app.space_mut().unwrap().active_tab, 1, "the tab did not change");

        // nothing above the tab bar, and the modifier must not fall through to it
        app.focus = Focus::Tabs;
        app.key(shift_alt(KeyCode::Up));
        assert_eq!(app.focus, Focus::Tabs);
        assert_eq!(app.space_mut().unwrap().active_tab, 1);
    }

    #[test]
    fn shift_option_and_an_arrow_leaves_the_tree_and_never_walks_it() {
        let mut app = with_one_space();
        app.spaces[0].files.tree = Some(crate::tree::Tree::new(PathBuf::from("/"), false));
        app.view.tree_rect = Some(Rect::new(80, 1, 40, 30));
        app.focus = Focus::Tree;

        // no preview column: one step left hands the keys back to the panes
        app.key(shift_alt(KeyCode::Left));
        assert_eq!(app.focus, Focus::Panes, "option+left leaves the tree");

        app.focus = Focus::Tree;
        for code in [KeyCode::Up, KeyCode::Down, KeyCode::Right] {
            app.key(shift_alt(code));
            assert_eq!(app.focus, Focus::Tree, "option+{code:?} stays put");
        }
        // and the tree never saw those arrows: they are the modifier's, not its own
        assert!(app.tree().is_some(), "the tree is still open and still holds the keys");
    }

    #[test]
    fn option_and_sideways_walks_the_panes_before_it_leaves_them() {
        let mut app = with_one_space();
        app.sidebar = false;
        let (first, second) = (1, 7);
        if let Some(t) = app.tab_mut() {
            t.layout = Layout::new(first);
            t.layout.split(Dir::Horizontal, second);
        }
        assert_eq!(app.tab().unwrap().layout.focused(), second, "the new pane takes the keys");

        app.key(shift_alt(KeyCode::Left));
        assert_eq!(app.focus, Focus::Panes, "still in the panes");
        assert_eq!(app.tab().unwrap().layout.focused(), first, "and one pane to the left");

        app.key(shift_alt(KeyCode::Right));
        assert_eq!(app.tab().unwrap().layout.focused(), second, "and back to the right");

        app.key(shift_alt(KeyCode::Right));
        assert_eq!(app.tab().unwrap().layout.focused(), second, "nothing to the right of the last pane");
        assert_eq!(app.focus, Focus::Panes, "and no tree open to step into");
    }

    #[test]
    fn the_f_keys_belong_to_the_pane_again() {
        use crossterm::event::{KeyEvent, KeyModifiers};
        let mut app = with_one_space();
        for n in 1..=12 {
            app.key(KeyEvent::new(KeyCode::F(n), KeyModifiers::NONE));
        }
        assert!(app.tree().is_none(), "no F key opens anything");
        assert!(matches!(app.overlay, Overlay::None), "and none of them opens an overlay");
    }

    #[test]
    fn shift_option_and_an_arrow_is_only_ever_for_leaving_an_area() {
        let mut app = with_one_space();
        app.key(shift_alt(KeyCode::Up));
        assert_eq!(app.focus, Focus::Tabs, "on the tab bar");

        // no tree open, so there is nothing to the right of the tab bar: the key does nothing
        // rather than falling through and switching tabs, which is what a bare arrow is for
        app.key(shift_alt(KeyCode::Right));
        assert_eq!(app.space_mut().unwrap().active_tab, 0, "the tab did not change");
        assert_eq!(app.focus, Focus::Tabs, "and nothing moved");

        // the bare arrow still picks the tab
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.space_mut().unwrap().active_tab, 1, "a bare arrow picks the next tab");

        // and the way out is still there
        app.key(shift_alt(KeyCode::Down));
        assert_eq!(app.focus, Focus::Panes);
    }

    #[test]
    fn a_step_at_an_edge_stops_rather_than_wrapping() {
        let mut app = with_one_space();
        app.key(shift_alt(KeyCode::Left));
        assert_eq!(app.focus, Focus::Sidebar);
        app.key(shift_alt(KeyCode::Left));
        assert_eq!(app.focus, Focus::Sidebar, "left of the sidebar is nothing, not the far right");

        app.key(shift_alt(KeyCode::Right));
        app.key(shift_alt(KeyCode::Right));
        assert_eq!(app.focus, Focus::Panes, "no tree open, so right of the panes is nothing");
    }

    #[test]
    fn esc_returns_to_the_panes_from_any_area() {
        use crossterm::event::KeyEvent;
        for step in [KeyCode::Left, KeyCode::Up] {
            let mut app = with_one_space();
            app.key(shift_alt(step));
            assert_ne!(app.focus, Focus::Panes, "the step moved somewhere");
            app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert_eq!(app.focus, Focus::Panes, "esc comes back from {:?}", step);
        }
    }

    #[test]
    fn bare_arrows_pick_a_tab_once_the_tab_bar_has_the_keys() {
        use crossterm::event::KeyEvent;
        let bare = |c| KeyEvent::new(c, KeyModifiers::NONE);
        let mut app = with_one_space();
        app.key(shift_alt(KeyCode::Up));
        assert_eq!(app.focus, Focus::Tabs);

        app.key(bare(KeyCode::Right));
        assert_eq!(app.space_mut().unwrap().active_tab, 1, "no modifier needed inside the bar");
        app.key(bare(KeyCode::Right));
        assert_eq!(app.space_mut().unwrap().active_tab, 1, "and it stops at the last one");
        app.key(bare(KeyCode::Left));
        assert_eq!(app.space_mut().unwrap().active_tab, 0);

        app.key(bare(KeyCode::Enter));
        assert_eq!(app.focus, Focus::Panes, "return takes the keys back to the pane");
    }

    #[test]
    fn the_offer_is_made_once_per_client_and_never_outside_a_multiplexer() {
        let mut app = inside_tmux(TmuxOffer::Ask);
        app.offer_outside_tmux(1);
        assert!(matches!(app.overlay, Overlay::Confirm(..)), "a choice is offered inside tmux");

        app.overlay = Overlay::None;
        app.offer_outside_tmux(1);
        assert!(matches!(app.overlay, Overlay::None), "the same client is not asked twice");
        app.offer_outside_tmux(2);
        assert!(matches!(app.overlay, Overlay::Confirm(..)), "a new client is asked");

        let mut app = inside_tmux(TmuxOffer::Ask);
        app.caps.mux = false;
        app.offer_outside_tmux(1);
        assert!(matches!(app.overlay, Overlay::None), "outside a multiplexer there is nothing to offer");

        let mut app = inside_tmux(TmuxOffer::Stay);
        app.offer_outside_tmux(1);
        assert!(matches!(app.overlay, Overlay::None), "stay: no offer");

        // Mid-work overlays are not interrupted.
        let mut app = inside_tmux(TmuxOffer::Ask);
        app.overlay = Overlay::Settings(crate::settings::Settings::new(&app.cfg));
        app.offer_outside_tmux(1);
        assert!(matches!(app.overlay, Overlay::Settings(_)));
    }

    #[test]
    fn the_client_is_asked_when_it_can_open_the_window_itself() {
        let mut app = inside_tmux(TmuxOffer::Ask);
        app.caps.opens_windows = true;
        app.default_state_root = false;
        app.open_outside_tmux();
        assert_eq!(app.to_client, crate::proto::OPEN_WINDOW, "the request goes to the client");
        assert!(app.opening.is_some(), "and the wait for it starts");
        assert!(app.notice.is_none(), "a test server is no obstacle: the client passes its own environment on");
    }

    #[test]
    fn a_server_outside_the_default_state_directory_offers_the_command() {
        let mut app = inside_tmux(TmuxOffer::NewWindow);
        app.default_state_root = false;
        app.offer_outside_tmux(1);
        let Overlay::Confirm(dialog, what) = &app.overlay else { panic!("a window cannot be opened, so it asks") };
        assert!(dialog.body.contains("nerd --resume"), "the command is the way out: {}", dialog.body);
        assert!(matches!(what, Pending::CopyResumeCommand));
        assert!(app.opening.is_none());
    }

    #[test]
    fn new_window_without_a_terminal_asks_instead_of_failing() {
        let mut app = inside_tmux(TmuxOffer::NewWindow);
        app.caps.terminal = None;
        app.offer_outside_tmux(1);
        assert!(matches!(app.overlay, Overlay::Confirm(..)), "nothing to open: ask");
        assert!(app.notice.is_none(), "no complaint on screen");
    }

    #[test]
    fn the_offer_says_why_it_opened_and_what_it_changes() {
        let mut app = inside_tmux(TmuxOffer::Ask);
        app.offer_outside_tmux(1);
        let Overlay::Confirm(dialog, what) = &app.overlay else { panic!("a dialog") };
        assert_eq!(dialog.title, "nerd is inside tmux");
        assert!(dialog.body.contains("carries no graphics"), "the reason: {}", dialog.body);
        assert!(dialog.body.contains("Ghostty"), "where it will open: {}", dialog.body);
        assert!(dialog.body.contains("stay as they are"), "what it does not touch: {}", dialog.body);
        assert!(matches!(what, Pending::LeaveTmux));
    }

    #[test]
    fn a_client_nerd_opened_itself_asks_instead_of_opening_another() {
        let mut app = inside_tmux(TmuxOffer::NewWindow);
        app.caps.opened_by_nerd = true;
        app.offer_outside_tmux(1);
        assert!(matches!(app.overlay, Overlay::Confirm(..)), "the chain stops at one window");
        assert!(app.opening.is_none());
    }

    #[test]
    fn a_stray_enter_stays_where_it_is() {
        let mut app = inside_tmux(TmuxOffer::Ask);
        app.offer_outside_tmux(1);
        let Overlay::Confirm(mut dialog, _) = std::mem::replace(&mut app.overlay, Overlay::None) else { panic!("a dialog") };
        let enter = crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
        assert_eq!(dialog.key(enter), crate::menu::ConfirmOutcome::No, "the harmless answer is the selected one");
    }

    #[test]
    fn naming_the_instance_writes_the_label_and_retitles_the_window() {
        crate::session::tests::with_temp_state_dir("app-rename", || {
            std::fs::create_dir_all(crate::session::instances_dir().join("1")).unwrap();
            let mut app = App::new(Config::default());
            app.run_ask("work".into(), &Ask::RenameInstance("1".into()));
            assert_eq!(crate::session::instance_label("1"), "work");
            assert_eq!(app.to_client, b"\x1b]2;nerd work\x07", "the window title changes at once");
            assert!(app.notice.is_none());

            app.to_client.clear();
            app.run_ask("12".into(), &Ask::RenameInstance("1".into()));
            assert_eq!(crate::session::instance_label("1"), "work", "a refused name leaves the old one");
            assert!(app.notice.as_deref().unwrap_or_default().contains("not renamed"), "{:?}", app.notice);
            assert!(app.to_client.is_empty());

            // Shown on another Mac: the title keeps saying which machine it is.
            app.caps.machine = Some("studio".into());
            app.run_ask("home".into(), &Ask::RenameInstance("1".into()));
            assert_eq!(app.to_client, b"\x1b]2;nerd home @ studio\x07");
        });
    }

    #[test]
    fn the_command_line_is_the_one_open_needs() {
        let argv = open_argv(
            std::path::Path::new("/Applications/Ghostty.app"),
            std::path::Path::new("/usr/local/bin/nerd"),
            "3",
        );
        assert_eq!(
            argv,
            [
                "/usr/bin/open",
                "-na",
                "/Applications/Ghostty.app",
                "--args",
                "-e",
                "/usr/local/bin/nerd",
                "--resume",
                "3",
                "--from-window"
            ]
        );
    }

    #[test]
    fn a_window_that_never_appears_leaves_the_command_on_screen() {
        let mut app = inside_tmux(TmuxOffer::Ask);
        app.opening = Some(Opening { pty: None, until: Instant::now() + Duration::from_secs(5), out: Vec::new(), app: "/Applications/Ghostty.app".into() });
        assert!(!app.tick_opening(), "the wait is not over");
        assert!(app.notice.is_none());

        app.opening = Some(Opening { pty: None, until: Instant::now() - Duration::from_secs(1), out: b"Unable to find application".to_vec(), app: "/Applications/Ghostty.app".into() });
        assert!(app.tick_opening(), "the wait ran out");
        assert!(app.notice.as_deref().unwrap_or_default().contains("nerd --resume"), "{:?}", app.notice);
        assert!(app.opening.is_none());
        assert!(!app.tick_opening(), "said once");
    }

    #[test]
    fn a_restored_agent_is_a_command_typed_into_a_shell() {
        let zsh = vec!["/bin/zsh".to_string()];
        assert_eq!(super::restored_command(&zsh, None, false), None, "a plain shell types nothing");
        let id = "0b5e7c3a-1d2f-4e6a-9b8c-7d6e5f4a3b2c";
        assert_eq!(
            super::restored_command(&zsh, Some(("claude", id)), false),
            Some(vec!["claude".into(), format!("--resume={id}")]),
            "its own session comes back"
        );
        assert_eq!(
            super::restored_command(&zsh, Some(("claude", "--dangerously-skip-permissions")), false),
            Some(vec!["claude".into()]),
            "a stored value that is not a session id never becomes a flag"
        );
        let agent = vec!["claude".to_string(), "a; b".to_string()];
        assert_eq!(super::restored_command(&agent, Some(("claude", "abc")), false), Some(agent.clone()), "a bad id falls back to the stored agent");
        assert_eq!(super::restore_line(&["claude".into(), format!("--resume={id}")]), Some(format!("claude --resume={id}\n")), "typed bare, so an alias still expands");
        assert_eq!(super::restore_line(&agent), Some("claude 'a; b'\n".into()), "one argument stays one argument");
        assert_eq!(super::restore_line(&["claude".into(), "a\x15b".into()]), None, "a control character is never typed");
        assert_eq!(
            super::restored_command(&zsh, Some(("claude", id)), true),
            Some(vec!["claude".into()]),
            "a session held elsewhere is never resumed twice"
        );
        let stale = vec!["claude".to_string(), "--resume".to_string(), "gone".to_string()];
        assert_eq!(
            super::restored_command(&stale, None, false),
            Some(vec!["claude".into()]),
            "an old snapshot's agent starts fresh, not on a session that moved on"
        );
        assert_eq!(super::restored_command(&zsh, Some(("codex", id)), false), Some(vec!["codex".into(), "--no-daemon".into(), "resume".into(), id.into()]), "each agent by its own line");
        let fresh = Some(vec!["codex".to_string(), "--no-daemon".into()]);
        assert_eq!(super::restored_command(&zsh, Some(("codex", id)), true), fresh, "not resumed: Codex starts fresh as its line starts it, which a This-folder-only pane allows");
        assert_eq!(super::restart_command(&zsh, None, Some("codex")), fresh, "no id, or the Isolation… restart: the same");
        assert_eq!(super::restart_command(&zsh, Some(("codex", id)), Some("codex")), Some(vec!["codex".into(), "--no-daemon".into(), "resume".into(), id.into()]));
        for m in crate::agents::builtins().iter().filter(|m| m.name != "codex") {
            assert_eq!(super::restart_command(&zsh, None, Some(&m.name)), Some(vec![m.program().to_string()]), "{}: its line without the resume part is its program", m.name);
        }
        assert_eq!(super::restored_command(&zsh, Some(("opencode", "ses_1")), false), Some(vec!["opencode".into(), "--session".into(), "ses_1".into()]));
        assert_eq!(super::restored_command(&zsh, Some(("cursor", id)), false), Some(vec!["cursor-agent".into()]), "Cursor does not resume: it starts fresh");
        assert_eq!(super::restored_command(&zsh, Some(("gone", id)), false), None, "an agent with no manifest now: the shell only");
        let gem = vec!["gemini".to_string(), "--resume".to_string(), "x".to_string()];
        assert_eq!(super::restored_command(&gem, None, false), Some(vec!["gemini".into()]), "its own flags stripped");
    }

    #[test]
    fn a_restarted_agent_starts_again_without_a_session() {
        let zsh = vec!["/bin/zsh".to_string(), "-l".to_string()];
        assert_eq!(super::restart_command(&zsh, None, Some("pi")), Some(vec!["pi".into()]), "the agent it ran, started fresh");
        assert_eq!(super::restart_command(&zsh, None, None), None, "a plain shell types nothing");
        assert_eq!(super::restart_command(&zsh, None, Some("gone")), None, "an agent with no manifest: the shell only");
        assert_eq!(super::restart_command(&zsh, Some(("pi", "019a2b3c-4d5e-7f60-8a9b-0c1d2e3f4a5b")), Some("pi")), Some(vec!["pi".into(), "--session".into(), "019a2b3c-4d5e-7f60-8a9b-0c1d2e3f4a5b".into()]), "its session resumed");
        let gem = vec!["gemini".to_string(), "--resume".to_string(), "x".to_string()];
        assert_eq!(super::restart_command(&gem, None, None), Some(vec!["gemini".into()]), "a pane started as the agent");
    }

    #[test]
    fn an_option_letter_means_one_thing_everywhere() {
        // The tree answers `option` letters of its own; none of them may be a global one, or
        // the global would swallow it before the tree ever saw it.
        for r in crate::tree::COMMAND.iter().filter(|r| r.alt) {
            if let KeyCode::Char(c) = r.code {
                assert!(
                    super::global_of(crate::keys::latin(c)).is_none(),
                    "{} is a global letter too",
                    r.label
                );
            }
        }
    }

    #[test]
    fn user_shell_comes_from_environment() {
        let sh = super::user_shell();
        assert!(sh.starts_with('/'), "the shell is given as a full path: {sh}");
    }

    /// A pane whose output the test feeds: the sender plays its reader, `master` takes its writes.
    fn fed_pane(app: &App, id: PaneId, master: Option<std::fs::File>) -> (Pane, std::sync::mpsc::SyncSender<Vec<u8>>) {
        let master = master.unwrap_or_else(|| std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap());
        let (pty, tx) = Pty::fake(id, master);
        let mut pane = agent_pane(app, id, Default::default());
        pane.pty = pty;
        (pane, tx)
    }

    #[test]
    fn a_flooding_pane_does_not_hold_back_a_quiet_one() {
        let mut app = with_one_space();
        let (flood, ftx) = fed_pane(&app, 1, None);
        let (quiet, qtx) = fed_pane(&app, 2, None);
        app.spaces[0].tabs[0].panes.insert(1, flood);
        app.spaces[0].tabs[1].panes.insert(2, quiet);
        for _ in 0..crate::pty::QUEUE {
            ftx.send(vec![b'y'; 8192]).unwrap();
        }
        qtx.send(b"quiet".to_vec()).unwrap();
        assert_eq!(app.pump_pty(Duration::ZERO), (true, true), "one round leaves the flood queued");
        assert!(app.pane(2).unwrap().term.screen().contents().contains("quiet"), "the quiet pane had its turn");
        let p = app.spaces[0].tabs[0].panes.get_mut(&1).unwrap();
        assert!(p.term.queued(), "the flood stopped inside its first chunk");
        assert_eq!(std::iter::from_fn(|| p.pty.next()).count(), crate::pty::QUEUE - 1, "the flood gave up after one slice");
    }

    #[test]
    fn three_flooding_panes_each_parse_one_slice_a_round() {
        let mut app = with_one_space();
        let mut keep = Vec::new();
        for (tab, id) in [(0, 1), (0, 2), (1, 3)] {
            let (pane, tx) = fed_pane(&app, id, None);
            for _ in 0..crate::pty::QUEUE {
                tx.send(vec![b'y'; 8192]).unwrap();
            }
            app.spaces[0].tabs[tab].panes.insert(id, pane);
            keep.push(tx);
        }
        let (quiet, qtx) = fed_pane(&app, 4, None);
        app.spaces[0].tabs[1].panes.insert(4, quiet);
        qtx.send(b"quiet".to_vec()).unwrap();
        assert_eq!(app.pump_pty(Duration::ZERO), (true, true));
        for id in [1, 2, 3] {
            assert_eq!(app.pane(id).unwrap().term.queued_len(), 8192 - crate::term::SLICE, "pane {id}");
        }
        assert!(app.pane(4).unwrap().term.screen().contents().contains("quiet"));
    }

    #[test]
    fn a_flood_in_chunks_smaller_than_a_slice_gives_way_after_one() {
        let mut app = with_one_space();
        let (flood, tx) = fed_pane(&app, 1, None);
        app.spaces[0].tabs[0].panes.insert(1, flood);
        for _ in 0..crate::pty::QUEUE {
            tx.send(vec![b'y'; crate::term::SLICE / 2]).unwrap();
        }
        assert_eq!(app.pump_pty(Duration::ZERO), (true, true));
        let p = app.spaces[0].tabs[0].panes.get_mut(&1).unwrap();
        assert_eq!(std::iter::from_fn(|| p.pty.next()).count(), crate::pty::QUEUE - 1);
    }

    /// A stream sent as 8 KiB chunks and pumped to the end, each turn with `deadline`.
    fn pumped(app: &App, raw: &[u8], deadline: Option<Instant>) -> (String, Vec<u8>) {
        let (mut pane, tx) = fed_pane(app, 1, None);
        pane.term = Term::new(120, 40, 1000);
        let mut chunks = raw.chunks(8192);
        let theme = app.theme;
        loop {
            let sent = chunks.next().map(|c| tx.send(c.to_vec()).unwrap()).is_some();
            let (_, left) = pane.pump(QUANTUM, deadline, false, &theme);
            if !sent && !left {
                break;
            }
        }
        pane.term.finish();
        (pane.term.full_state(), pane.term.dump())
    }

    #[test]
    fn output_parsed_a_slice_a_turn_ends_as_it_does_parsed_at_once() {
        let app = with_one_space();
        for (name, raw) in crate::term::corpus() {
            let sliced = pumped(&app, &raw, Some(Instant::now()));
            let whole = pumped(&app, &raw, None);
            assert!(sliced == whole, "{name}");
        }
    }

    #[test]
    fn a_chunk_is_answered_once_after_its_last_slice() {
        use std::io::Read;
        let mut app = with_one_space();
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (pane, tx) = fed_pane(&app, 1, Some(std::fs::File::from(std::os::fd::OwnedFd::from(theirs))));
        app.spaces[0].tabs[0].panes.insert(1, pane);
        let chunk = [&b"\r\n"[..], &vec![b'x'; 3 * crate::term::SLICE], b"\x1b[6n"].concat();
        let mut want = Term::new(80, 24, 100);
        want.feed(&chunk);
        let (row, col) = want.screen().cursor_position();
        tx.send(chunk).unwrap();
        let mut turns = 0;
        while app.pump_pty(Duration::ZERO).1 {
            turns += 1;
        }
        assert!(turns >= 3, "{turns} turns");
        ours.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 64];
        while let Ok(n) = (&ours).read(&mut b) {
            got.extend_from_slice(&b[..n]);
        }
        assert_eq!(String::from_utf8_lossy(&got), format!("\x1b[{};{}R", row + 1, col + 1), "one answer, from after the whole chunk");
    }

    #[test]
    fn an_update_that_ends_is_parsed_whole_beside_a_flood() {
        let mut app = with_one_space();
        let (flood, ftx) = fed_pane(&app, 1, None);
        let (frame, tx) = fed_pane(&app, 2, None);
        app.spaces[0].tabs[0].panes.insert(1, flood);
        app.spaces[0].tabs[1].panes.insert(2, frame);
        for _ in 0..crate::pty::QUEUE {
            ftx.send(b"\x1b#8".repeat(2730)).unwrap();
        }
        let update = [&b"\x1b[?2026h"[..], &b"0123456789abcdef\r\n".repeat(40 * 1024 / 18), b"\x1b[?2026l"].concat();
        for c in update.chunks(8192) {
            tx.send(c.to_vec()).unwrap();
        }
        app.pump_pty(Duration::ZERO);
        assert!(app.pane(2).unwrap().term.holding(), "the update is held while it lasts");
        // The round that takes its end: the update is released and parsed in that same turn.
        for _ in 0..8 {
            app.pump_pty(Duration::ZERO);
            if !app.pane(2).unwrap().term.holding() {
                break;
            }
        }
        let t = &app.pane(2).unwrap().term;
        // The turn is promised whole only within the frame allowance (wall-clock): a frame cut sooner than 8 ms is a defect.
        assert!(!t.holding(), "the ended update was released in the turn that took its end");
        assert!(!t.queued() || t.cut_after.is_some_and(|d| d >= PUMP_BUDGET * 2), "the ended update was parsed whole, or cut only after its allowance: {:?}", t.cut_after);
        assert!(t.screen().contents().contains("0123456789abcdef"));
        assert!(app.pane(1).unwrap().term.queued(), "the flood still gave way after one slice");
    }

    /// S6: `cargo test --release --bin nerd -- --ignored --nocapture measure_rounds`.
    #[test]
    #[ignore]
    fn measure_rounds() {
        let mut app = with_one_space();
        let mut keep = Vec::new();
        for id in 1..=4 {
            let (mut pane, tx) = fed_pane(&app, id, None);
            pane.term = Term::new(600, 170, 1000);
            for _ in 0..8 {
                tx.send(b"\x1b#8".repeat(2730)).unwrap();
            }
            app.spaces[0].tabs[id % 2].panes.insert(id, pane);
            keep.push(tx);
        }
        let frame = crate::term::corpus().into_iter().find(|(n, _)| n == "agent-wide").unwrap().1;
        let (start, end) = (frame.windows(8).position(|w| w == b"\x1b[?2026h").unwrap(), frame.windows(8).position(|w| w == b"\x1b[?2026l").unwrap() + 8);
        let (mut pane, tx) = fed_pane(&app, 5, None);
        pane.term = Term::new(600, 170, 1000);
        app.spaces[0].tabs[1].panes.insert(5, pane);
        tx.send(frame[start..end].to_vec()).unwrap();
        let (mut longest, mut rounds) = (Duration::ZERO, 0);
        loop {
            let t = Instant::now();
            let (_, more) = app.pump_pty(PUMP_BUDGET);
            longest = longest.max(t.elapsed());
            rounds += 1;
            if rounds == 1 {
                println!("frame of {} bytes beside four DECALN floods: parsed whole in round 1: {}", end - start, !app.pane(5).unwrap().term.queued());
            }
            if !more {
                break;
            }
        }
        println!("four panes flooding DECALN at 600x170: {rounds} rounds, longest pump_pty {:.1} ms", longest.as_secs_f64() * 1e3);
    }

    #[test]
    fn a_pane_whose_program_left_parses_its_flood_a_turn_at_a_time_then_closes() {
        let mut app = with_one_space();
        let (mut pane, tx) = fed_pane(&app, 1, None);
        pane.argv = vec!["claude".into()];
        app.spaces[0].tabs[0].panes.insert(1, pane);
        for _ in 0..crate::pty::QUEUE {
            tx.send(b"\x1b#8".repeat(2730)).unwrap();
        }
        app.exited((1, None));
        let t0 = Instant::now();
        app.pump_pty(Duration::ZERO);
        assert!(!app.settle_exits_at(t0 + Duration::from_millis(150)), "past its wait, output still queued: it stays");
        assert!(app.pane(1).unwrap().term.queued());
        drop(tx);
        while app.pump_pty(Duration::from_millis(50)).1 {}
        assert!(app.settle_exits_at(t0 + Duration::from_millis(200)), "the reader ended and the queue drained");
        assert!(app.pane(1).is_none());

        let (mut pane, tx) = fed_pane(&app, 2, None);
        pane.argv = vec!["claude".into()];
        app.spaces[0].tabs[0].panes.insert(2, pane);
        for _ in 0..crate::pty::QUEUE {
            tx.send(b"\x1b#8".repeat(2730)).unwrap();
        }
        app.exited((2, None));
        let t0 = Instant::now();
        app.pump_pty(Duration::ZERO);
        assert!(!app.settle_exits_at(t0 + Duration::from_millis(1900)));
        assert!(app.settle_exits_at(t0 + Duration::from_millis(2100)), "2 s after the exit the rest goes");
        assert!(app.pane(2).is_none());
    }

    #[test]
    fn a_block_editor_is_pumped_and_closes_with_its_editor_while_its_space_stays() {
        let mut app = with_one_space();
        let (shell, _shell_tx) = fed_pane(&app, 1, None);
        app.spaces[0].tabs[0].panes.insert(1, shell);
        for id in [5, 6] {
            let (pane, _) = fed_pane(&app, id, None);
            app.spaces[0].files.editors.add(pane);
        }
        let (pane, tx) = fed_pane(&app, 7, None);
        app.spaces[0].files.editors.add(pane);
        tx.send(b"block editor here".to_vec()).unwrap();
        app.pump_pty(Duration::from_millis(50));
        assert!(app.pane(7).unwrap().term.screen().live_contents().contains("block editor here"), "pumped like a tab pane");
        assert_eq!(app.locate(7), Some(Place::Files(0)));
        assert!(!app.tab_panes().any(|p| p.id == 7) && app.all_panes().any(|p| p.id == 7), "no one reaches it, nerd runs it");
        app.exited((7, Some("code 0".into())));
        drop(tx);
        while app.pump_pty(Duration::from_millis(50)).1 {}
        assert!(app.settle_exits_at(Instant::now() + Duration::from_secs(1)), "its exit closes it");
        assert!(app.pane(7).is_none() && app.spaces.len() == 1 && app.spaces[0].tabs.len() == 2, "the space and its tabs stay");
        let e = &app.spaces[0].files.editors;
        assert_eq!(e.layout.as_ref().map(|l| l.pane_ids().len()), Some(2), "its place in the block goes");
        for id in [5, 6] {
            app.drop_pane(id, None);
        }
        assert!(app.spaces[0].files.editors.layout.is_none() && app.pane(1).is_some(), "the last editor leaves no layout; the shell stays");
    }

    #[test]
    fn a_block_editor_gets_its_spawn_answer_and_a_failed_one_closes_it_alone() {
        let mut app = with_one_space();
        let (shell, _tx) = fed_pane(&app, 1, None);
        app.spaces[0].tabs[0].panes.insert(1, shell);
        let pane = starting_pane(&app, 5, &["/bin/sh"]);
        app.spaces[0].files.editors.add(pane);
        assert!(app.spawn_wait().is_some(), "an Update waits for it too");
        app.pane_mut(5).unwrap().pty.overdue();
        let pane = starting_pane(&app, 2, &["/bin/sh"]);
        app.spaces[0].tabs[1].panes.insert(2, pane);
        assert!(!app.spawned((2, Ok((None, master().0)))));
        assert!(!app.tick_spawns() && app.pane(5).is_some(), "any answer from the broker resets the block editor's wait too");
        assert!(!app.spawned((5, Ok((None, master().0)))));
        assert!(app.pane(5).is_some_and(|p| !p.pty.starting()), "attached");
        let pane = starting_pane(&app, 6, &["/bin/sh"]);
        app.spaces[0].files.editors.add(pane);
        app.pane_mut(6).unwrap().pty.overdue();
        assert!(app.tick_spawns());
        assert!(app.pane(6).is_none() && app.pane(5).is_some() && app.pane(1).is_some(), "only the failed one closed");
        let next = app.next_id;
        assert!(!app.restart_pane(5), "a block editor is never given a shell");
        assert_eq!(app.next_id, next, "not even tried: no id was taken for one");
        assert!(app.spaces[0].files.editors.panes.get(&5).is_some_and(|p| p.argv == ["/bin/sh"]), "pane 5 is as it was");
    }

    #[test]
    fn a_block_editor_is_probed_and_ticked_like_a_tab_pane() {
        crate::session::tests::with_temp_state_dir("block-probe", || {
            let mut app = with_one_space();
            let (mut pane, _tx) = fed_pane(&app, 5, None);
            // No agent: the probe then leaves the hook's state files alone.
            (pane.agent, pane.pty.child_pid, pane.cwd) = (None, Some(std::process::id()), PathBuf::from("/nonexistent"));
            app.spaces[0].files.editors.add(pane);
            app.pane_mut(5).unwrap().pty.stalled = true;
            app.probed_at = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
            app.tick_states();
            assert_eq!(app.notice.as_deref(), Some("pane is not reading input"), "its state is ticked");
            let here = std::env::current_dir().unwrap();
            until(&mut app, "the probe's answer for the block editor", |a| a.pane(5).is_some_and(|p| p.cwd == here));
        });
    }

    #[test]
    fn a_stop_dumps_tab_panes_and_never_a_block_editor_s_unsaved_text() {
        crate::session::tests::with_temp_state_dir("block-dump", || {
            let mut app = with_one_space();
            let (shell, _t1) = fed_pane(&app, 1, None);
            app.spaces[0].tabs[0].panes.insert(1, shell);
            let (ed, _t2) = fed_pane(&app, 5, None);
            app.spaces[0].files.editors.add(ed);
            app.dump_screens();
            assert!(crate::session::screen_path(1).exists());
            assert!(!crate::session::screen_path(5).exists(), "a restart brings no editor back to show it");
        });
    }

    #[test]
    fn a_block_editor_hears_the_theme_turn() {
        use std::io::Read;
        let mut app = with_one_space();
        let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (pty, _tx) = Pty::fake(5, std::fs::File::from(std::os::fd::OwnedFd::from(ours)));
        let mut pane = Pane::new(5, Term::new(80, 24, 100), pty, PathBuf::from("/"), Vec::new());
        pane.term.theme_notify = true;
        app.spaces[0].files.editors.add(pane);
        app.cfg.theme = crate::config::ThemeMode::Auto;
        app.caps.dark = Some(!app.theme_dark);
        app.apply_theme();
        theirs.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut got = [0u8; 64];
        let n = theirs.read(&mut got).unwrap();
        assert_eq!(&got[..n], crate::term::theme_report(app.theme_dark).as_slice());
    }

    #[test]
    fn the_last_pane_of_a_space_with_block_editors_leaving_gets_a_shell_and_the_space_stays() {
        let one_shell = |app: &mut App| {
            app.spaces[0].tabs.truncate(1);
            let (mut shell, tx) = fed_pane(app, 1, None);
            shell.argv = shell_argv();
            app.spaces[0].tabs[0].panes.insert(1, shell);
            drop(tx);
        };
        let leave = |app: &mut App| {
            app.exited((1, Some("code 0".into())));
            while app.pump_pty(Duration::from_millis(20)).1 {}
            app.settle_exits_at(Instant::now() + Duration::from_secs(1));
        };
        let mut app = with_one_space();
        one_shell(&mut app);
        leave(&mut app);
        assert!(app.spaces.is_empty(), "with no editor in its block the space closes, as before");

        let mut app = with_one_space();
        one_shell(&mut app);
        let (ed, _t) = fed_pane(&app, 5, None);
        app.spaces[0].files.editors.add(ed);
        let body = match app.confirm_overlay(Pending::ClosePane) {
            Overlay::Confirm(c, _) => c.body.clone(),
            _ => panic!("close pane asks"),
        };
        assert!(body.starts_with("2 panes will close"), "closing that pane takes the space and its editor: {body}");
        // No broker in a unit test: no shell starts, and the pane stays rather than the space going.
        leave(&mut app);
        assert!(app.pane(1).is_some() && app.pane(5).is_some() && app.spaces.len() == 1, "nothing closed");
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("stays open for its editors")), "{:?}", app.notice);
        let new = app.next_id;
        app.shell_in_place(1, |id, _| Ok(Pty::fake(id, std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap()).0));
        let tab = &app.spaces[0].tabs[0];
        assert_eq!((tab.layout.pane_ids(), tab.panes.get(&new).map(|p| p.argv.clone())), (vec![new], Some(shell_argv())), "a shell took its place");
        assert!(app.pane(1).is_none() && app.pane(5).is_some(), "the editor stays");
    }

    /// Space 0 with one tab holding shell pane 1, and editor pane 5 in its block.
    fn lone_shell_and_an_editor() -> App {
        let mut app = with_one_space();
        app.spaces[0].tabs.truncate(1);
        let (mut shell, _) = fed_pane(&app, 1, None);
        shell.argv = shell_argv();
        app.spaces[0].tabs[0].panes.insert(1, shell);
        let (ed, _) = fed_pane(&app, 5, None);
        app.spaces[0].files.editors.add(ed);
        app.next_id = 10;
        app
    }

    #[test]
    fn a_shell_in_place_the_broker_refuses_or_never_answers_keeps_the_space_and_its_editors() {
        crate::session::tests::with_temp_state_dir("in-place-refused", || {
            for silent in [false, true] {
                let mut app = lone_shell_and_an_editor();
                let bell = app.bell.clone();
                app.shell_in_place(1, |id, _| Ok(Pty::waiting(id, 80, 24, bell)));
                assert!(app.pane(10).is_some_and(|p| p.pty.starting()), "the shell is on its way");
                if silent {
                    app.pane_mut(10).unwrap().pty.overdue();
                    assert!(app.tick_spawns());
                } else {
                    app.spawned((10, Err("openpty: out of ptys".into())));
                }
                assert!(app.spaces.len() == 1 && app.pane(5).is_some(), "silent {silent}: nothing closed");
                assert!(app.pane(10).is_some_and(|p| !p.pty.starting()), "silent {silent}: the pane stays, ended");
                assert!(app.notice.as_deref().is_some_and(|n| n.ends_with("the space stays open for its editors")), "{:?}", app.notice);
                assert!(!app.tick_spawns() && app.spawn_wait().is_none(), "it is not failed again, and nothing waits on it");
                assert!(app.handover_panes(&[]).is_ok_and(|h| h.iter().any(|p| p.id == 10)), "an Update still carries it");
                app.handover_failed();
            }
        });
    }

    #[test]
    fn a_late_answer_for_a_pane_given_up_on_is_sent_away_and_the_pane_stays() {
        use std::io::Read;
        let mut app = lone_shell_and_an_editor();
        let bell = app.bell.clone();
        app.shell_in_place(1, |id, _| Ok(Pty::waiting(id, 80, 24, bell)));
        app.pane_mut(10).unwrap().pty.overdue();
        assert!(app.tick_spawns());
        assert!(app.pane(10).is_some_and(|p| !p.pty.starting() && p.pty.gave_up()), "given up");
        let (fd, mut theirs) = master();
        assert!(app.spawned((10, Ok((Some(4242), fd)))), "the shell that came late is killed, not left in the broker");
        let _ = theirs.set_read_timeout(Some(Duration::from_secs(2)));
        assert_eq!(theirs.read(&mut [0u8; 8]).unwrap(), 0, "its master was dropped");
        app.exited((10, Some("signal 1 (SIGHUP)".into())));
        assert!(!app.settle_exits_at(Instant::now() + Duration::from_secs(1)), "its exit closes nothing");
        assert!(app.pane(10).is_some_and(|p| p.pty.child_pid.is_none()) && app.pane(5).is_some() && app.next_id == 11, "the pane stays as it was");
    }

    #[test]
    fn a_shell_in_place_that_leaves_at_once_is_not_replaced_again() {
        let mut app = lone_shell_and_an_editor();
        app.shell_in_place(1, |id, _| Ok(Pty::fake(id, std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap()).0));
        app.notice = None;
        app.drop_pane(10, Some("code 1"));
        assert_eq!(app.next_id, 11, "no second shell was tried");
        assert!(app.pane(10).is_some() && app.pane(5).is_some() && app.spaces.len() == 1);
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("its shell left at once (code 1)")), "{:?}", app.notice);
        // One that lived past the start is replaced as usual (no broker here, so that try fails and says so).
        app.shells_in_place.insert(10, Instant::now().checked_sub(Duration::from_secs(3)).unwrap());
        app.notice = None;
        app.drop_pane(10, Some("code 0"));
        assert_eq!(app.next_id, 12, "a new shell was tried");
        assert!(app.notice.as_deref().is_some_and(|n| n.contains("the shell would not start again")), "{:?}", app.notice);
    }

    #[test]
    fn closing_the_last_pane_by_hand_closes_its_space_and_a_lone_pane_with_another_tab_closes_only_its_tab() {
        let mut app = lone_shell_and_an_editor();
        app.perform(Pending::ClosePane);
        assert!(app.spaces.is_empty(), "confirmed by hand, with its editors counted: the space closes");

        let mut app = with_one_space();
        let (mut shell, tx) = fed_pane(&app, 1, None);
        shell.argv = shell_argv();
        app.spaces[0].tabs[0].panes.insert(1, shell);
        let (other, _t) = fed_pane(&app, 2, None);
        app.spaces[0].tabs[1].panes.insert(2, other);
        let (ed, _t2) = fed_pane(&app, 5, None);
        app.spaces[0].files.editors.add(ed);
        let next = app.next_id;
        drop(tx);
        app.exited((1, Some("code 0".into())));
        while app.pump_pty(Duration::from_millis(20)).1 {}
        assert!(app.settle_exits_at(Instant::now() + Duration::from_secs(1)));
        assert!(app.spaces[0].tabs.len() == 1 && app.pane(1).is_none() && app.pane(2).is_some() && app.pane(5).is_some(), "only its tab closed");
        assert!(app.next_id == next && app.notice.is_none(), "no shell was put in its place");
    }

    #[test]
    fn a_block_editor_s_held_update_is_drawn_once_it_is_stale() {
        let mut app = with_one_space();
        let (ed, tx) = fed_pane(&app, 5, None);
        app.spaces[0].files.editors.add(ed);
        tx.send(b"\x1b[?2026hhalf a frame".to_vec()).unwrap();
        app.pump_pty(Duration::from_millis(50));
        assert!(app.pane(5).unwrap().term.holding(), "a synchronized update began");
        std::thread::sleep(Duration::from_millis(200));
        app.tick_states();
        assert!(!app.pane(5).unwrap().term.holding(), "it is drawn as it is once it has been open too long");
    }

    #[test]
    fn a_space_that_does_not_come_back_ends_the_editors_handed_over_with_it() {
        let mut app = App::new(Config::default());
        let ed = PaneSnapshot { id: 5, cwd: "/".into(), argv: editor::editor_argv(&user_shell(), "vim", None, "/x", true), agent_session: None, agent: crate::session::default_agent(), label: None, title: None, cols: 80, rows: 24, isolation: Default::default() };
        let shell = PaneSnapshot { id: 1, argv: shell_argv(), ..ed.clone() };
        let tab = TabSnapshot { name: None, layout: crate::layout::Snapshot::Pane(1), panes: vec![shell], focused: 1, isolation_new: None };
        let files = crate::session::FilesSnapshot { layout: Some(crate::layout::Snapshot::Pane(5)), focused: 5, panes: vec![ed], ..Default::default() };
        let snap = WorkspaceSnapshot { version: 2, active_space: 0, spaces: vec![SpaceSnapshot { name: None, cwd: "/".into(), tabs: vec![tab], active_tab: 0, isolation_new: None, files }] };
        let mut made = Vec::new();
        // The tab's shell did not survive the handover; its editor did.
        app.rebuild_tabs(&snap, true, |a, ps| {
            made.push(ps.id);
            (ps.id == 5).then(|| Pane { argv: ps.argv.clone(), ..fed_pane(a, 5, None).0 })
        });
        assert!(app.spaces.is_empty());
        assert_eq!(made, [1, 5], "the editor's descriptor was taken up, and its pane dropped with the space, not left open");
    }

    #[test]
    fn a_restart_brings_no_block_editor_back() {
        crate::session::tests::with_temp_state_dir("restore-block", || {
            let mut app = with_one_space();
            app.spaces[0].tabs.truncate(1);
            let (shell, _tx) = fed_pane(&app, 1, None);
            app.spaces[0].tabs[0].panes.insert(1, shell);
            let (mut ed, _) = fed_pane(&app, 5, None);
            ed.argv = editor::editor_argv(&user_shell(), "vim", None, "/x", true);
            app.spaces[0].files.editors.add(ed);
            app.spaces[0].files.editors.opened.insert(5, [PathBuf::from("/x")].into());
            crate::session::save(&app.snapshot()).unwrap();
            // No broker in a unit test: every pane a restore tries fails and is named, so the notice says which were tried.
            let mut again = App::new(Config::default());
            again.restore();
            assert_eq!(again.notice.as_deref().map(|n| n.starts_with("1 pane not restored: ")), Some(true), "only the tab's shell: {:?}", again.notice);
            let snap = crate::session::load().unwrap();
            assert_eq!(snap.spaces[0].files.panes.len(), 1, "it is in the snapshot, for an Update");
            let mut made = Vec::new();
            let mut back = App::new(Config::default());
            back.rebuild_tabs(&snap, false, |a, ps| {
                made.push(ps.id);
                Some(fed_pane(a, ps.id, None).0)
            });
            assert_eq!(made, [1], "no editor, and no shell in its place");
            let e = &back.spaces[0].files.editors;
            assert!(e.panes.is_empty() && e.layout.is_none() && e.opened.is_empty());
        });
    }

    #[test]
    fn the_tree_as_each_space_left_it_comes_back_after_a_restart_and_an_update() {
        let (mut app, a) = tree_on("tree-kept", &[("top.txt", "t")]);
        std::fs::create_dir_all(a.join("sub/inner")).unwrap();
        std::fs::write(a.join("sub/inner/deep.txt"), "d").unwrap();
        app.spaces.push(Space { name: None, cwd: "/".into(), tabs: Vec::new(), active_tab: 0, isolation_new: None, files: Default::default() });
        for (si, id) in [(0, 1), (1, 2)] {
            let (pane, _) = fed_pane(&app, id, None);
            app.spaces[si].tabs.push(Tab { name: None, layout: Layout::new(id), panes: HashMap::from([(id, pane)]), isolation_new: None });
        }
        app.toggle_tree();
        let t = app.tree_mut().unwrap();
        t.goto_root(a.join("sub"));
        t.select_path(&a.join("sub/inner/deep.txt"));
        app.spaces[0].files.folded = true;
        let snap: WorkspaceSnapshot = serde_json::from_slice(&serde_json::to_vec(&app.snapshot()).unwrap()).unwrap();
        assert!(serde_json::to_value(&snap.spaces[1]).unwrap().get("files").is_none(), "a space with nothing in its block writes nothing for it");
        for editors in [false, true] {
            let mut back = App::new(Config::default());
            back.rebuild_tabs(&snap, editors, |a, ps| Some(fed_pane(a, ps.id, None).0));
            let f = &back.spaces[0].files;
            let t = f.tree.as_ref().expect("open in the space it was open in");
            assert_eq!((t.root(), t.selected_path()), (a.join("sub").as_path(), Some(a.join("sub/inner/deep.txt").as_path())), "update: {editors}");
            assert!(f.folded && back.spaces[1].files.tree.is_none() && !back.spaces[1].files.folded, "and closed where it was closed");
        }
        std::fs::remove_dir_all(a.join("sub")).unwrap();
        let mut gone = App::new(Config::default());
        gone.rebuild_tabs(&snap, false, |a, ps| Some(fed_pane(a, ps.id, None).0));
        assert_eq!(gone.spaces[0].files.tree.as_ref().map(|t| t.root()), Some(a.as_path()), "a folder gone since: the space's own");
        let _ = std::fs::remove_dir_all(&a);
    }

    #[test]
    fn closing_a_space_or_its_last_tab_counts_the_block_editors_it_takes() {
        let mut app = with_one_space();
        for id in [1, 2] {
            let (pane, _) = fed_pane(&app, id, None);
            app.spaces[0].tabs[id - 1].panes.insert(id, pane);
        }
        for id in [5, 6] {
            let (pane, _) = fed_pane(&app, id, None);
            app.spaces[0].files.editors.add(pane);
        }
        let body = |app: &mut App, what: Pending| match app.confirm_overlay(what) {
            Overlay::Confirm(c, _) => c.body.clone(),
            _ => panic!("a close that does not ask"),
        };
        assert!(body(&mut app, Pending::CloseSpace(0)).starts_with("4 panes will close"), "two tab panes and two editors");
        assert!(body(&mut app, Pending::RemoveWorktree(0)).contains("4 panes will close"));
        assert!(body(&mut app, Pending::CloseTab(0)).starts_with("1 pane will close"), "the space keeps its block while a tab is left");
        app.close_tab(0, 1);
        assert!(body(&mut app, Pending::CloseTab(0)).starts_with("3 panes will close"), "its last tab takes the block with it");
        assert!(matches!(app.stop_overlay(), Overlay::Confirm(c, _) if c.body.starts_with("3 panes close")), "stopping the server counts them too");
    }

    #[test]
    fn each_chunk_is_answered_from_where_it_left_the_cursor() {
        use std::io::Read;
        let mut app = with_one_space();
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (pane, tx) = fed_pane(&app, 1, Some(std::fs::File::from(std::os::fd::OwnedFd::from(theirs))));
        app.spaces[0].tabs[0].panes.insert(1, pane);
        tx.send(b"ab\x1b[6n".to_vec()).unwrap();
        tx.send(b"\r\n\x1b[6n".to_vec()).unwrap();
        while app.pump_pty(Duration::ZERO).1 {}
        ours.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut got = Vec::new();
        while got.len() < 12 {
            let mut b = [0u8; 64];
            let n = (&ours).read(&mut b).unwrap();
            got.extend_from_slice(&b[..n]);
        }
        assert_eq!(got, b"\x1b[1;3R\x1b[2;1R", "two chunks, two cursors");
    }

    #[test]
    fn an_exit_waits_for_the_last_output_of_its_pane() {
        let mut app = with_one_space();
        let (pane, tx) = fed_pane(&app, 1, None);
        app.spaces[0].tabs[0].panes.insert(1, pane);
        tx.send(b"queued before the notice\r\n".to_vec()).unwrap();
        app.exited((1, None));
        app.pump_pty(PUMP_BUDGET);
        assert!(!app.settle_exits(), "its reader is still there");
        tx.send(b"resume with: claude --resume x".to_vec()).unwrap();
        app.pump_pty(PUMP_BUDGET);
        assert!(!app.settle_exits());
        let text = app.pane(1).unwrap().term.screen().contents();
        assert!(text.contains("queued before the notice") && text.contains("claude --resume x"), "{text}");
        drop(tx);
        app.pump_pty(PUMP_BUDGET);
        assert!(app.settle_exits(), "the reader ended: the pane goes at once");
        assert!(app.pane(1).is_none());

        // A background job can hold the terminal open: its reader never ends, so the wait does.
        let (pane, _held) = fed_pane(&app, 2, None);
        app.spaces[0].tabs[0].panes.insert(2, pane);
        app.exits.push((2, Instant::now()));
        assert!(app.settle_exits());
        assert!(app.pane(2).is_none());
    }

    #[test]
    fn a_turn_reads_each_screen_once_for_the_state() {
        let mut app = with_one_space();
        for (tab, id) in [(0, 1), (1, 2)] {
            let mut pane = agent_pane(&app, id, Default::default());
            pane.term.set_blocked_text(crate::agents::blocked_text(Some("claude")));
            pane.term.feed(b"working");
            app.spaces[0].tabs[tab].panes.insert(id, pane);
        }
        crate::term::CONTENTS.with(|c| c.set(0));
        app.tick_states();
        let mut tui = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        tui.draw(|f| {
            crate::ui::frame(f, &mut app);
        })
        .unwrap();
        assert_eq!(crate::term::CONTENTS.with(|c| c.get()), 2, "one per pane, ticks and frame together");
    }

    #[test]
    fn a_second_notice_for_one_pane_does_not_close_the_shell_that_replaced_it() {
        let mut app = with_one_space();
        let mut dead = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let gone = dead.id();
        dead.wait().unwrap();
        let (mut pane, _tx) = fed_pane(&app, 1, None);
        pane.pty.child_pid = Some(gone);
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.exited((1, None));
        app.exited((1, None));
        assert_eq!(app.exits.len(), 1, "one pane, one pending exit");

        // The shell given back has a live process: a notice for the one before it is stale.
        app.exits.clear();
        app.spaces[0].tabs[0].panes.get_mut(&1).unwrap().pty.child_pid = Some(std::process::id());
        app.exited((1, None));
        assert!(app.exits.is_empty());
        assert!(!app.settle_exits() && app.pane(1).is_some());
    }

    /// A pane whose process the broker has not answered for yet.
    fn starting_pane(app: &App, id: PaneId, argv: &[&str]) -> Pane {
        Pane { argv: argv.iter().map(|s| s.to_string()).collect(), pty: Pty::waiting(id, 80, 24, app.bell.clone()), ..agent_pane(app, id, Default::default()) }
    }

    fn master() -> (std::os::fd::OwnedFd, std::os::unix::net::UnixStream) {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        (ours.into(), theirs)
    }

    #[test]
    fn an_answer_attaches_its_pane_and_an_early_exit_is_decided_then() {
        let mut app = with_one_space();
        let pane = starting_pane(&app, 1, &["/bin/sh"]);
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app.exited((1, None));
        assert!(app.exits.is_empty(), "held: the pid is not known yet");
        assert!(!app.settle_exits() && app.pane(1).is_some(), "a starting pane is left alone");
        let mut dead = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let gone = dead.id();
        dead.wait().unwrap();
        app.spawned((1, Ok((Some(gone), master().0))));
        assert!(!app.pane(1).unwrap().pty.starting());
        assert_eq!(app.exits.len(), 1, "the held notice names a dead process");
    }

    #[test]
    fn an_answer_nobody_waits_for_closes_its_master() {
        use std::io::Read;
        let mut app = with_one_space();
        let (fd, mut theirs) = master();
        app.spawned((9, Ok((None, fd))));
        // macOS refuses the option on a socket already closed at the other end; the read then ends at once.
        let _ = theirs.set_read_timeout(Some(Duration::from_secs(2)));
        assert_eq!(theirs.read(&mut [0u8; 8]).unwrap(), 0, "the master was dropped");
        assert!(app.pane(9).is_none() && app.notice.is_none());
    }

    #[test]
    fn a_failed_spawn_closes_the_pane_and_says_why() {
        crate::session::tests::with_temp_state_dir("spawn-failed", || {
            let mut app = with_one_space();
            // An agent pane: a failure must close it, not start a shell in its place.
            let pane = starting_pane(&app, 1, &["claude"]);
            app.spaces[0].tabs[0].panes.insert(1, pane);
            app.spawned((1, Err("no such file".into())));
            assert!(app.pane(1).is_none());
            assert_eq!(app.notice.as_deref(), Some("failed to launch claude: no such file"));
            let log = std::fs::read_to_string(crate::session::state_dir().join("daemon.log")).unwrap_or_default();
            assert!(log.contains("pane 1: failed to launch claude: no such file"), "{log}");
            assert!(!log.contains("would not start"), "no shell was tried: {log}");
        });
    }

    #[test]
    fn a_stray_answer_for_a_live_pane_leaves_its_process_alone() {
        let mut app = with_one_space();
        let (pane, _tx) = fed_pane(&app, 1, None);
        app.spaces[0].tabs[0].panes.insert(1, pane);
        assert!(!app.spawned((1, Ok((None, master().0)))), "a live pane's id is never sent away");
        assert!(app.pane(1).is_some());
        assert!(app.spawned((9, Ok((None, master().0)))), "nobody waits for 9");
    }

    #[test]
    fn a_failed_last_pane_does_not_detach_and_a_fresh_space_is_tried_once() {
        let mut app = App::new(Config::default());
        let pane = starting_pane(&app, 1, &["/bin/sh"]);
        app.spaces.push(Space { name: None, cwd: PathBuf::from("/nonexistent"), tabs: vec![Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, pane)]), isolation_new: None }], active_tab: 0, isolation_new: None, files: Default::default() });
        app.next_id = 2;
        app.spawned((1, Err("no such directory".into())));
        assert!(app.quit.is_none(), "the client stays");
        // No broker in a test: the fresh space's shell fails at once, and nothing loops.
        assert_eq!((app.fresh, app.next_id), (Some(2), 3), "one fresh space was tried");
        assert!(app.spaces.is_empty());
        let pane = starting_pane(&app, 2, &["/bin/sh"]);
        app.spaces.push(Space { name: None, cwd: PathBuf::from("/"), tabs: vec![Tab { name: None, layout: Layout::new(2), panes: HashMap::from([(2, pane)]), isolation_new: None }], active_tab: 0, isolation_new: None, files: Default::default() });
        app.spawned((2, Err("again".into())));
        assert_eq!(app.next_id, 3, "the fresh space failing is not tried again");
        assert!(app.quit.is_none());
    }

    #[test]
    fn ids_continue_past_a_handover_so_a_late_answer_finds_no_new_pane() {
        let mut app = App::new(Config::default());
        let h: crate::session::Handover = serde_json::from_value(serde_json::json!({"snapshot": {"version": 2, "spaces": []}, "panes": [], "broker_fd": 3, "listener_fd": 4, "client": null, "next_id": 10})).unwrap();
        app.adopt(&h, &[]);
        assert_eq!(app.alloc_id(), 10);
        let old: crate::session::Handover = serde_json::from_value(serde_json::json!({"snapshot": {"version": 2, "spaces": []}, "panes": [], "broker_fd": 3, "listener_fd": 4, "client": null})).unwrap();
        assert_eq!(old.next_id, 0, "an older build's handover reads as before");
    }

    #[test]
    fn a_silent_broker_fails_starting_panes_and_any_answer_resets_the_wait() {
        let mut app = with_one_space();
        let pane = starting_pane(&app, 1, &["/bin/sh"]);
        app.spaces[0].tabs[0].panes.insert(1, pane);
        let pane = starting_pane(&app, 2, &["/bin/sh"]);
        app.spaces[0].tabs[1].panes.insert(2, pane);
        assert!(!app.tick_spawns(), "within the wait");
        for id in [1, 2] {
            app.pane_mut(id).unwrap().pty.overdue();
        }
        app.spawned((2, Ok((None, master().0))));
        assert!(!app.tick_spawns() && app.pane(1).is_some(), "the broker answered, so pane 1 waits again");
        assert!(app.spawn_wait().is_some());
        app.pane_mut(1).unwrap().pty.overdue();
        assert!(app.tick_spawns());
        assert!(app.pane(1).is_none(), "the silent broker failed it");
        assert!(app.notice.as_deref().unwrap_or_default().contains("the broker did not answer"), "{:?}", app.notice);
        assert!(app.spawn_wait().is_none(), "nothing waits");
    }

    #[test]
    fn the_open_helper_gets_its_answer_by_id() {
        let mut app = with_one_space();
        let op = |pty| Opening { pty: Some(pty), until: Instant::now() + Duration::from_secs(5), out: Vec::new(), app: "/Applications/Ghostty.app".into() };
        app.opening = Some(op(Pty::waiting(5, 1, 1, app.bell.clone())));
        assert!(app.spawn_wait().is_some(), "an Update waits for it too");
        app.spawned((5, Ok((None, master().0))));
        assert!(app.opening.as_ref().and_then(|o| o.pty.as_ref()).is_some_and(|p| !p.starting()));
        app.opening = Some(op(Pty::waiting(6, 1, 1, app.bell.clone())));
        app.spawned((6, Err("denied".into())));
        assert!(app.opening.is_none());
        assert!(app.notice.as_deref().unwrap_or_default().contains("could not start the terminal: denied"), "{:?}", app.notice);
    }

    #[test]
    fn a_program_that_asks_but_never_reads_loses_replies_not_memory() {
        crate::session::tests::with_temp_state_dir("unread", || {
            let mut app = with_one_space();
            let (_unread, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let (pane, tx) = fed_pane(&app, 1, Some(std::fs::File::from(std::os::fd::OwnedFd::from(theirs))));
            app.spaces[0].tabs[0].panes.insert(1, pane);
            let log = || std::fs::read_to_string(crate::session::state_dir().join("daemon.log")).unwrap_or_default();
            // Each chunk asks 2000 times: a 12 KB reply, so the socket fills in a few.
            let mut first_drop = None;
            for i in 0..crate::pty::WRITES + 64 {
                tx.send(b"\x1b[6n".repeat(2000)).unwrap();
                while app.pump_pty(Duration::ZERO).1 {}
                if first_drop.is_none() && log().contains("replies dropped") {
                    first_drop = Some(i);
                }
            }
            let at = first_drop.expect("the queue never filled");
            assert!(at <= crate::pty::WRITES + 8, "the queue held {at} replies");
            assert_eq!(log().matches("replies dropped").count(), 1, "one line per pane");
            app.key(crossterm::event::KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
            app.tick_states();
            assert_eq!(app.notice.as_deref(), Some("pane is not reading input"));
        });
    }

    #[test]
    fn a_pane_that_keeps_printing_does_not_hold_an_update_or_a_stop() {
        crate::session::tests::with_temp_state_dir("refill", || {
            let mut app = with_one_space();
            let (pane, tx) = fed_pane(&app, 1, None);
            app.spaces[0].tabs[0].panes.insert(1, pane);
            let producer = std::thread::spawn(move || while tx.send(b"y\r\n".to_vec()).is_ok() {});
            assert_eq!(app.handover_panes(&[]).unwrap().len(), 1);
            app.dump_screens();
            drop(app);
            producer.join().unwrap();
        });
    }

    /// A pane whose program's input comes out of the stream returned.
    fn socket_pane(app: &App, id: PaneId) -> (Pane, std::os::unix::net::UnixStream) {
        use std::os::fd::IntoRawFd;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut pane = agent_pane(app, id, Default::default());
        pane.pty = Pty::adopt(id, theirs.into_raw_fd(), None, 80, 24, app.bell.clone(), None).unwrap();
        ours.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        (pane, ours)
    }

    /// A 160×40 window: one tab with pane 1, the tree open, and editor 5 in the block; their input comes out of the streams.
    fn block_with_an_editor(tag: &str) -> (App, PathBuf, std::os::unix::net::UnixStream, std::os::unix::net::UnixStream) {
        let (mut app, dir) = tree_on(tag, &[("a.txt", "x")]);
        app.cfg.editor = "vim".into();
        app.screen = Rect::new(0, 0, 160, 40);
        let (shell, work) = socket_pane(&app, 1);
        app.spaces[0].tabs.push(Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, shell)]), isolation_new: None });
        let (mut ed, editor) = socket_pane(&app, 5);
        ed.label = Some("vim".into());
        app.spaces[0].files.editors.add(ed);
        app.next_id = 10;
        app.toggle_tree();
        (app, dir, work, editor)
    }

    #[test]
    fn the_block_s_editor_takes_the_content_part_with_no_frame_and_the_panes_stay_as_they_were() {
        let (mut app, dir, _w, _e) = block_with_an_editor("block-geometry");
        let a = crate::ui::areas(&app, app.screen);
        let (slot, pair) = (a.content.expect("the block shows its editor"), a.pair.unwrap());
        assert!(slot.x > pair.x && slot.right() + 2 == pair.right() && slot.y == pair.y + 1 && slot.bottom() + 1 == pair.bottom(), "inside the frame, at its outer edge, every row: {slot:?} in {pair:?}");
        let block = app.block_geometry(a.content);
        assert_eq!(block.iter().map(|g| (g.id, g.rect, g.inner)).collect::<Vec<_>>(), [(5, slot, slot)], "no frame of its own");
        let work = |app: &mut App, a: &crate::ui::Areas| app.pane_geometry(a.panes).iter().map(|g| (g.id, g.rect, g.text)).collect::<Vec<_>>();
        let with = work(&mut app, &a);
        let ed = app.spaces[0].files.editors.remove(5).unwrap();
        let without = crate::ui::areas(&app, app.screen);
        assert_eq!((without.panes, work(&mut app, &without)), (a.panes, with.clone()), "the work panes neither shrink nor gain a border for it");
        app.spaces[0].files.editors.add(ed);

        app.sync_sizes(&a);
        let size = |app: &App, id| app.pane(id).map(|p| (p.pty.cols, p.pty.rows));
        assert_eq!(size(&app, 5), Some((block[0].text.width, block[0].text.height)), "the editor is sized to its part");
        assert_eq!(size(&app, 1), Some((with[0].2.width, with[0].2.height)));

        app.pane_mut(5).unwrap().term.feed(b"hello from the editor");
        let shown = screen(&mut app);
        let line = shown.lines().nth(slot.y as usize).unwrap();
        assert_eq!(line.chars().skip(slot.x as usize).take(21).collect::<String>(), "hello from the editor", "{shown}");
        assert_eq!((app.view.content_rect, app.view.preview_rect), (Some(slot), None), "the content part is the editor's, not the preview's");
        assert!(app.view.hits.panes.iter().any(|h| h.id == 5 && h.inner == block[0].text), "the mouse reaches it");
        assert!(app.view.hits.borders.is_empty(), "no border between it and the panes");

        // A click on it gives it the keys; one on the work pane takes them back.
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (slot.x + 2, slot.y + 2));
        assert_eq!((app.focus, app.key_pane()), (Focus::Content, Some(5)));
        let pane = app.view.hits.panes.iter().find(|h| h.id == 1).unwrap().inner;
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (pane.x + 2, pane.y + 2));
        assert_eq!((app.focus, app.key_pane()), (Focus::Panes, Some(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keys_a_paste_and_the_search_reach_the_block_s_editor_while_it_has_the_keys_and_insert_path_the_tab_s_pane() {
        let (mut app, dir, mut work, mut editor) = block_with_an_editor("block-keys");
        screen(&mut app);
        app.focus = Focus::Content;
        app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!((written(&mut editor), written(&mut work)), (b"x".to_vec(), Vec::new()), "a key");
        app.paste("pasted");
        assert!(String::from_utf8_lossy(&written(&mut editor)).contains("pasted") && written(&mut work).is_empty(), "a paste");
        app.key(alt('/'));
        assert_eq!(app.search.as_ref().map(|(id, _)| *id), Some(5), "the search in the pane");
        app.key(alt('/'));
        assert!(app.search.is_none());
        app.tree_outcome(crate::tree::Outcome::InsertPath(dir.join("a.txt")));
        let mut typed = Vec::new();
        loop {
            let b = written(&mut work);
            if b.is_empty() {
                break;
            }
            typed.extend(b);
        }
        assert!(String::from_utf8_lossy(&typed).ends_with("a.txt") && written(&mut editor).is_empty(), "a path goes to the tab's pane: {typed:?}");
        assert_eq!(app.focus, Focus::Panes);
        app.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!((written(&mut work), written(&mut editor)), (b"y".to_vec(), Vec::new()), "back in the panes");
        app.focus = Focus::Tree;
        assert_eq!(app.key_pane(), Some(1), "the tree's keys leave the tab's pane where it was");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_and_full_screen_act_on_the_block_s_editor_split_opens_its_file_in_another_and_restart_does_not() {
        let (mut app, dir, _w, _e) = block_with_an_editor("block-actions");
        let (second, _s) = socket_pane(&app, 6);
        app.spaces[0].files.editors.add(second);
        screen(&mut app);
        app.focus = Focus::Content;
        assert_eq!(app.key_pane(), Some(6), "the block's focused editor");
        let menu = rows(app.pane_menu(6, (1, 1)));
        assert!(menu.iter().any(|r| r.starts_with("Split right")) && menu.iter().any(|r| r.starts_with("Split down")), "{menu:?}");
        assert!(rows(app.pane_menu(1, (1, 1))).iter().any(|r| r.starts_with("Split right")), "a tab's pane splits as before");
        app.key(alt('\\'));
        assert_eq!(app.next_id, 10, "an editor that names no file of its own splits into nothing");
        app.spaces[0].files.editors.shown.insert(6, dir.join("a.txt"));
        for (key, next) in [('\\', 11), ('-', 12)] {
            app.notice = None;
            app.key(alt(key));
            let notice = app.notice.clone().unwrap_or_default();
            // No broker in a unit test: the editor nerd tried to start says what it was.
            assert!(notice.starts_with("failed to launch ") && notice.contains("nerd-editor") && notice.contains(&*dir.join("a.txt").to_string_lossy()), "{key}: {notice}");
            assert_eq!((app.next_id, app.spaces[0].tabs[0].layout.pane_count()), (next, 1), "{key}: an editor on its file, never a shell");
        }
        assert_eq!(app.spaces[0].files.editors.panes.len(), 2);

        app.key(alt('z'));
        assert!(app.spaces[0].files.editors.layout.as_ref().unwrap().is_zoomed() && !app.spaces[0].tabs[0].layout.is_zoomed(), "full screen in the block");
        app.key(alt('z'));
        assert!(!app.spaces[0].files.editors.layout.as_ref().unwrap().is_zoomed());

        assert!(matches!(app.run_action(Action::Isolation, &MenuCtx::Pane(6)), Overlay::None), "a block editor keeps the isolation it started with");
        let Overlay::Isolation(w) = app.run_action(Action::Isolation, &MenuCtx::Pane(1)) else { panic!("its Isolation window") };
        assert!(w.restart, "a tab's pane keeps its restart");
        app.overlay = Overlay::None;

        app.key(alt('w'));
        let Overlay::Confirm(c, Pending::ClosePane) = &app.overlay else { panic!("close pane asks") };
        assert!(c.body.starts_with("1 pane will close") && c.about == "claude", "{} / {}", c.body, c.about);
        app.overlay = Overlay::None;
        app.perform(Pending::ClosePane);
        assert!(app.pane(6).is_none() && app.pane(5).is_some() && app.pane(1).is_some(), "only that editor closed");
        app.sync_tree();
        assert_eq!((app.focus, app.key_pane()), (Focus::Content, Some(5)), "the block's other editor has the keys");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The open requests a fake vim has been sent so far.
    fn vim_calls(vim: &mut std::os::unix::net::UnixStream) -> Vec<serde_json::Value> {
        use std::io::Read;
        let mut bytes = Vec::new();
        let mut b = [0u8; 4096];
        while let Ok(n @ 1..) = vim.read(&mut b) {
            bytes.extend_from_slice(&b[..n]);
        }
        serde_json::Deserializer::from_slice(&bytes).into_iter::<serde_json::Value>().map(Result::unwrap).collect()
    }

    fn vim_call(path: &std::path::Path, line: u32, id: i64) -> serde_json::Value {
        serde_json::json!(["call", "NerdOpen", [path.to_string_lossy(), line, 0], -id])
    }

    /// A PNG's signature and header, 640×480: enough to be a picture to the preview and to Kitty's bytes.
    fn png_head() -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend(640u32.to_be_bytes());
        png.extend(480u32.to_be_bytes());
        png.extend([8, 6, 0, 0, 0]);
        png
    }

    /// The explicit open waiting for the preview worker's word on its file has had it.
    fn sorted(app: &mut App) {
        until(app, "the preview worker's word on the file", |a| a.files().is_some_and(|f| f.opening.is_none()));
    }

    /// The selected file is the one the preview shows.
    fn previewed(app: &mut App, what: &str) {
        until(app, what, |a| {
            a.sync_tree();
            let t = a.tree().unwrap();
            t.selected_file().is_some_and(|f| t.shown_preview().is_some_and(|p| p.path == f))
        });
    }

    /// Every act of the person's that moves the tree's selection, each checked by `after`: a key, a left click, the
    /// wheel with the keys in the content part and in the tree, a right click, a paste and typing in the filter.
    fn acts_that_move_the_selection(app: &mut App, dir: &std::path::Path, mut after: impl FnMut(&mut App, &str)) {
        for f in ["b", "c", "d", "e", "f", "g", "h"] {
            std::fs::write(dir.join(format!("{f}.txt")), f).unwrap();
        }
        app.tree_mut().unwrap().reload();
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        screen(app);
        let rows = app.view.tree_rect.expect("the rows are drawn");
        let selected = |app: &App| app.tree().and_then(|t| t.selected_file()).map(std::path::Path::to_path_buf);
        let moved = |app: &App, at: &Option<PathBuf>, what: &str| assert!(selected(app).is_some() && selected(app) != *at, "{what} moved the selection");
        app.focus = Focus::Tree;
        press(app, KeyCode::Down);
        assert_eq!(selected(app), Some(dir.join("b.txt")));
        after(app, "a key");
        let at = selected(app);
        let row = row_of(app, "e.txt");
        mouse_at(app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), row);
        mouse_at(app, crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left), row);
        moved(app, &at, "a left click");
        after(app, "a left click on a row");
        screen(app);
        app.focus = Focus::Content;
        let at = selected(app);
        mouse_at(app, crossterm::event::MouseEventKind::ScrollDown, (rows.x + 2, rows.y + 1));
        moved(app, &at, "the wheel");
        after(app, "the wheel, with the keys in the content part");
        screen(app);
        app.focus = Focus::Tree;
        let at = selected(app);
        mouse_at(app, crossterm::event::MouseEventKind::ScrollUp, (rows.x + 2, rows.y + 1));
        moved(app, &at, "the wheel");
        after(app, "the wheel, with the keys in the tree");
        screen(app);
        let at = selected(app);
        let row = row_of(app, "c.txt");
        mouse_at(app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right), row);
        assert!(matches!(app.overlay, Overlay::Menu(..)), "the row's menu");
        app.overlay = Overlay::None;
        moved(app, &at, "a right click");
        after(app, "a right click");
        screen(app);
        app.focus = Focus::Tree;
        app.paste("g");
        assert_eq!(selected(app), Some(dir.join("g.txt")), "the paste moved the selection to its first match");
        after(app, "a paste into the filter");
        screen(app);
        app.focus = Focus::Tree;
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert_eq!(selected(app), Some(dir.join("e.txt")), "the filter's first match");
        after(app, "typing in the filter");
        app.focus = Focus::Tree;
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        screen(app);
    }

    #[test]
    fn a_selection_beside_the_block_s_editor_shows_the_file_over_it_and_sends_it_nothing_and_enter_opens_it_there() {
        let (mut app, dir, _w, _e) = block_with_an_editor("select-beside");
        let mut vim = app.fake_vim(5);
        let peer = vim.try_clone().unwrap();
        acts_that_move_the_selection(&mut app, &dir, |app, what| {
            app.tick_editor();
            assert_eq!(vim_calls(&mut peer.try_clone().unwrap()), Vec::<serde_json::Value>::new(), "{what}: the editor is sent nothing");
            assert_eq!((app.next_id, app.notice.as_deref()), (10, None), "{what}: nothing starts");
            assert!(app.preview_covers_editor() && app.chosen().is_empty(), "{what}: the preview covers the editor, and no file is chosen");
            previewed(app, what);
            screen(app);
            assert!(app.view.content_rect.is_none() && app.view.preview_rect.is_some() && !app.view.hits.panes.iter().any(|h| h.id == 5), "{what}: the preview in the editor's place");
            app.back_to_editor();
            screen(app);
            assert!(app.view.content_rect.is_some() && !app.preview_covers_editor(), "{what}: Back to editor shows it again");
        });
        app.focus = Focus::Tree;
        press(&mut app, KeyCode::Enter);
        sorted(&mut app);
        assert_eq!(vim_calls(&mut vim), [vim_call(&dir.join("a.txt"), 0, 1)], "Enter on a text file: one open");
        assert_eq!((app.focus, app.key_pane(), app.next_id), (Focus::Content, Some(5), 10), "the editor has the keys; nothing started");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_key_right_after_a_selection_that_covers_the_editor_goes_to_the_tree_not_the_hidden_editor() {
        let (mut app, dir, _w, mut editor) = block_with_an_editor("select-then-key");
        std::fs::write(dir.join("b.txt"), "y").unwrap();
        std::fs::write(dir.join("c.txt"), "z").unwrap();
        app.tree_mut().unwrap().reload();
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        screen(&mut app);
        let rows = app.view.tree_rect.expect("the rows are drawn");
        app.focus = Focus::Content;
        // The wheel and the key in one batch: no frame between them.
        mouse_at(&mut app, crossterm::event::MouseEventKind::ScrollDown, (rows.x + 2, rows.y + 1));
        let at = app.tree().unwrap().selection();
        assert_eq!(app.focus, Focus::Tree, "the keys leave the covered editor at once");
        press(&mut app, KeyCode::Up);
        assert_eq!(written(&mut editor), Vec::<u8>::new(), "the hidden editor got no key");
        assert_ne!(app.tree().unwrap().selection(), at, "the tree took it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_search_result_only_shows_its_file_over_the_block_s_editor() {
        let (mut app, dir, _w, _e) = block_with_an_editor("select-search");
        std::fs::write(dir.join("b.txt"), "the found file").unwrap();
        let mut vim = app.fake_vim(5);
        screen(&mut app);
        app.focus = Focus::Content;
        let hit = crate::find::Outcome::Act(crate::find::Target::File(dir.join("b.txt")), "b.txt".into());
        app.overlay = app.find_outcome(crate::find::Find::new(), hit);
        app.tick_editor();
        assert_eq!(vim_calls(&mut vim), Vec::<serde_json::Value>::new(), "the editor is sent nothing");
        assert_eq!((app.next_id, app.focus), (10, Focus::Tree), "nothing starts; the keys are the tree's");
        assert!(app.preview_covers_editor(), "the preview covers the editor");
        until(&mut app, "the found file in the preview", |a| screen(a).contains("the found file"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_selection_with_no_editor_in_the_block_starts_none_and_shows_the_file_and_enter_starts_one() {
        let (mut app, dir) = tree_on("select-alone", &[("a.txt", "x")]);
        app.cfg.editor = "vim".into();
        let (shell, _w) = socket_pane(&app, 1);
        app.spaces[0].tabs.push(Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, shell)]), isolation_new: None });
        app.next_id = 10;
        app.editors_listen();
        app.toggle_tree();
        acts_that_move_the_selection(&mut app, &dir, |app, what| {
            assert_eq!((app.next_id, app.notice.as_deref()), (10, None), "{what}: no editor starts");
            previewed(app, what);
        });
        app.focus = Focus::Tree;
        press(&mut app, KeyCode::Enter);
        sorted(&mut app);
        let notice = app.notice.take().unwrap_or_default();
        // No broker in a unit test: the editor nerd tried to start says what it was.
        assert!(notice.starts_with("failed to launch ") && notice.contains("nerd-editor") && notice.contains(&*dir.join("a.txt").to_string_lossy()), "{notice}");
        assert_eq!(app.next_id, 11, "Enter starts one editor");
        app.cfg.preview = false;
        press(&mut app, KeyCode::Down);
        assert!(!app.files().unwrap().over, "File preview off: a selection shows nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn back_to_editor_and_escape_in_the_preview_over_it_give_the_editor_back_its_place_and_the_keys() {
        let (mut app, dir, _w, _e) = block_with_an_editor("back-to-editor");
        std::fs::write(dir.join("pic.png"), png_head()).unwrap();
        app.graphics = true;
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        let _vim = app.fake_vim(5);
        let back = |app: &App| rows(app.tree_menu(dir.join("pic.png"), false, (1, 1))).iter().any(|r| r.starts_with("Back to editor"));
        screen(&mut app);
        let slot = app.view.content_rect.expect("the editor shows");
        assert!(!back(&app), "no item while the editor shows");
        for by_menu in [false, true] {
            app.focus = Focus::Tree;
            app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
            press(&mut app, KeyCode::Down);
            sorted(&mut app);
            app.tree_mut().unwrap().show_preview();
            until(&mut app, "the picture", |a| {
                a.sync_tree();
                a.tree().and_then(|t| t.shown_preview()).is_some_and(|p| p.path.ends_with("pic.png"))
            });
            let (_, out) = frame(&mut app);
            assert!(String::from_utf8_lossy(&out).contains("\x1b_Ga=T") && back(&app), "{by_menu}: the picture over the editor, and the item");
            let item = |app: &App| rows(app.tree_menu(dir.join("pic.png"), false, (1, 1))).into_iter().find(|r| r.starts_with("Back to editor"));
            assert!(item(&app).is_some_and(|r| r.contains('[')), "the keys in the preview: Escape is shown");
            app.tree_mut().unwrap().show_rows();
            assert_eq!(item(&app).as_deref(), Some("Back to editor"), "the keys on the rows: Escape there does not go back");
            app.tree_mut().unwrap().show_preview();
            if by_menu {
                app.run_action(Action::TreeBackToEditor, &MenuCtx::Tree(dir.join("pic.png")));
            } else {
                press(&mut app, KeyCode::Esc);
            }
            let (_, out) = frame(&mut app);
            assert_eq!(out, crate::preview::clear_image_bytes(1), "{by_menu}: the picture is deleted");
            assert_eq!((app.focus, app.key_pane(), app.view.content_rect), (Focus::Content, Some(5), Some(slot)), "{by_menu}: the editor shows, with the keys");
            assert!(!back(&app));
        }
        app.focus = Focus::Tree;
        app.tree_mut().unwrap().show_preview();
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Panes, "over nothing, Escape in the preview hands the keys to the pane as before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_in_editor_sends_a_picture_to_the_preview_and_an_svg_or_text_to_the_editor() {
        let (mut app, dir, _w, _e) = block_with_an_editor("edit-routes");
        std::fs::write(dir.join("pic.png"), png_head()).unwrap();
        std::fs::write(dir.join("logo.svg"), "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"8\" height=\"8\"/>").unwrap();
        let mut vim = app.fake_vim(5);
        screen(&mut app);
        app.focus = Focus::Tree;
        app.tree_mut().unwrap().select_path(&dir.join("pic.png"));
        app.key(alt('e'));
        sorted(&mut app);
        app.tick_editor();
        assert_eq!(vim_calls(&mut vim), Vec::<serde_json::Value>::new(), "a picture is not sent");
        assert!(app.files().unwrap().over && app.next_id == 10 && app.focus == Focus::Tree, "it shows in the preview, the keys stay");
        app.tree_mut().unwrap().select_path(&dir.join("logo.svg"));
        app.key(alt('e'));
        sorted(&mut app);
        app.tick_editor();
        assert_eq!(vim_calls(&mut vim), [vim_call(&dir.join("logo.svg"), 0, 1)], "an SVG is edited");
        assert_eq!((app.focus, app.key_pane()), (Focus::Content, Some(5)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pane 1 shows `text` on its first row, in `dir`; Control + click on its column `col`, with no card over the row.
    fn ctrl_click(app: &mut App, dir: &std::path::Path, text: &str, col: u16) {
        app.toast = None;
        let p = app.pane_mut(1).unwrap();
        p.cwd = dir.to_path_buf();
        p.term.feed(format!("\x1b[2J\x1b[H{text}").as_bytes());
        screen(app);
        let inner = app.view.hits.panes.iter().find(|h| h.id == 1).expect("pane 1 drawn").inner;        let down = crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left);
        app.mouse(crossterm::event::MouseEvent { kind: down, column: inner.x + col, row: inner.y, modifiers: KeyModifiers::CONTROL }, app.screen);
    }

    #[test]
    fn control_click_on_a_text_file_s_path_and_line_opens_it_in_the_block_s_editor_at_that_line() {
        let (mut app, dir, _w, _e) = block_with_an_editor("ctrl-click");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/x.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("pic.png"), png_head()).unwrap();
        let mut vim = app.fake_vim(5);
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, "error at src/x.rs:12: here", 12);
        assert_eq!(vim_calls(&mut vim), [vim_call(&dir.join("src/x.rs"), 12, 1)], "one open, at its line");
        assert_eq!((app.focus, app.key_pane(), app.tab().map(|t| t.layout.focused())), (Focus::Content, Some(5), Some(1)), "the keys go to the editor, as an explicit open gives them; the tab's focus stays");
        assert_eq!((app.next_id, app.chosen()), (10, &[dir.join("src/x.rs")][..]), "nothing started; a file chosen, as an explicit open is");
        assert!(app.to_system().is_empty());
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, "see ./pic.png", 6);
        ctrl_click(&mut app, &dir, "src/gone.rs:3", 2);
        let path = |p: &str, line| crate::links::Link::Path { path: p.into(), line };
        assert_eq!(app.to_system(), [path("./pic.png", None), path("src/gone.rs", Some(3))], "a picture and a missing file go to the system, as before");
        assert_eq!((vim_calls(&mut vim), app.focus), (Vec::new(), Focus::Panes), "the editor gets neither, the keys stay");
        app.close_tree();
        ctrl_click(&mut app, &dir, "src/x.rs", 2);
        assert!(app.tree().is_some(), "the closed block opens");
        assert_eq!((app.focus, app.key_pane()), (Focus::Content, Some(5)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_click_in_a_narrowed_pane_never_reaches_an_editor_wider_than_that_pane() {
        let (mut app, dir, _w, _e) = block_with_an_editor("ctrl-click-narrow");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/x.rs"), "fn main() {}\n").unwrap();
        let mut vim = app.fake_vim(5);
        app.focus = Focus::Panes;
        app.pane_mut(1).unwrap().isolation = crate::policy::Isolation { files: crate::policy::Files::Folder, network: crate::policy::Network::None };
        ctrl_click(&mut app, &dir, "error at src/x.rs:12: here", 12);
        assert!(vim_calls(&mut vim).is_empty(), "the open editor, started with the tab's wider access, is told nothing");
        assert!(app.notice.as_deref().is_some_and(|n| n.starts_with("Not opened: the editor has wider access")), "{:?}", app.notice);
        assert!(app.chosen().is_empty());
    }

    #[test]
    fn control_click_on_a_text_file_gives_an_editor_wider_than_the_tab_nothing_and_the_preview_says_why() {
        let (mut app, dir, _w, _e) = block_with_an_editor("ctrl-click-wider");
        std::fs::write(dir.join("a.txt"), "the tree's own file\n").unwrap();
        std::fs::create_dir_all(dir.join(".hid")).unwrap();
        std::fs::write(dir.join(".hid/b.txt"), "the clicked file\n").unwrap();
        let away = dir.with_extension("away");
        std::fs::create_dir_all(&away).unwrap();
        std::fs::write(away.join("c.txt"), "a file outside the tree\n").unwrap();
        let mut vim = app.fake_vim(5);
        app.spaces[0].tabs[0].isolation_new = Some(crate::policy::Isolation { files: crate::policy::Files::Folder, ..Default::default() });
        app.tree_mut().unwrap().set_hidden(false);
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, "./.hid/b.txt:4", 1);
        assert_eq!((vim_calls(&mut vim), app.next_id), (Vec::new(), 10), "nothing sent, nothing started");
        let f = app.files().unwrap();
        assert_eq!((f.over, f.unreachable.as_deref()), (true, Some("Editing here is off: this editor has wider access than this tab. Use Open in new editor pane.")));
        assert!(app.to_system().is_empty(), "a text file never goes to the system");
        assert_eq!(app.tree().unwrap().selected_file(), Some(dir.join(".hid/b.txt").as_path()), "the clicked file is selected, hidden or not");
        until(&mut app, "the clicked file in the preview", |a| screen(a).contains("the clicked file"));
        let s = screen(&mut app);
        assert!(s.contains("/.hid/b.txt · 17B · text") && s.contains("Editing here is off") && !s.contains("the tree's own file"), "its path on top, the why-line, its text, not the tree's file:\n{s}");
        let shared = dir.with_extension("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("x.md"), "a linked file\n").unwrap();
        std::os::unix::fs::symlink(&shared, dir.join("docs")).unwrap();
        ctrl_click(&mut app, &dir, "docs/x.md", 1);
        assert_eq!(app.tree().map(|t| (t.root().to_path_buf(), t.selected_file().map(std::path::Path::to_path_buf))), Some((dir.clone(), Some(dir.join("docs/x.md")))), "a folder linked inside the tree keeps the file inside it");
        until(&mut app, "the linked file in the preview", |a| screen(a).contains("a linked file"));
        let _ = std::fs::remove_dir_all(&shared);
        let outside = format!("../{}/c.txt", away.file_name().unwrap().to_string_lossy());
        let kept = |app: &App| app.tree().map(|t| (t.root().to_path_buf(), t.selected_file().map(std::path::Path::to_path_buf), t.view()));
        let tree_before = kept(&app);
        ctrl_click(&mut app, &dir, &outside, 1);
        assert_eq!(kept(&app), tree_before, "outside the tree: its root, selection and view stay as they were");
        until(&mut app, "the file outside the tree in the preview", |a| screen(a).contains("a file outside the tree"));
        let s = screen(&mut app);
        assert!(s.contains("/c.txt · 24B · text") && s.contains("Editing here is off") && !s.contains("a linked file"), "its path on top, the why-line, its text:\n{s}");
        let c = away.canonicalize().unwrap().join("c.txt");
        let p = app.view.preview_rect.expect("the preview is drawn");
        app.open_context_menu(p.x + 2, p.y + 3);
        let menu = std::mem::replace(&mut app.overlay, Overlay::None);
        let Overlay::Menu(_, MenuCtx::Tree(for_file)) = &menu else { panic!("a menu over the preview") };
        assert_eq!(for_file, &c, "the menu is for the file the preview shows");
        let items = rows(menu);
        for want in ["Back to editor [esc]", "~Open in editor", "Open in new editor pane", "Open in its app", "Insert path into pane", "Copy path"] {
            assert!(items.iter().any(|i| i == want), "{want} in {items:?}: Open in editor greyed while the editor cannot take it");
        }
        assert!(!items.iter().any(|i| i.starts_with("Rename") || i.starts_with("Delete")), "nothing that changes a row of the tree: {items:?}");
        app.run_action(Action::TreeCopy, &MenuCtx::Tree(c.clone()));
        assert_eq!(app.toast, Some(format!("copied: {}", c.display())), "Copy path copies the file shown, not the selection");
        assert_eq!(kept(&app), tree_before, "the menu moved nothing in the tree");
        assert_eq!((app.focus, app.tree().map(crate::tree::Tree::in_preview)), (Focus::Tree, Some(true)), "the keys are on the preview");
        app.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::ALT));
        press(&mut app, KeyCode::Enter);
        assert_eq!((kept(&app), vim_calls(&mut vim), app.tree().unwrap().aside() == Some(c.as_path())), (tree_before.clone(), Vec::new(), true), "no key acts on the tree's selected row");
        press(&mut app, KeyCode::Tab);
        until(&mut app, "the selection back after Tab to the rows", |a| !screen(a).contains("a file outside the tree"));
        press(&mut app, KeyCode::Down);
        until(&mut app, "the tree's file after a move", |a| screen(a).contains("the tree's own file"));
        ctrl_click(&mut app, &dir, &outside, 1);
        until(&mut app, "the file outside the tree again", |a| screen(a).contains("a file outside the tree"));
        let rows = app.view.tree_rect.expect("the tree is drawn");
        app.mouse(crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::ScrollUp, column: rows.x + 2, row: rows.y + 2, modifiers: KeyModifiers::NONE }, app.screen);
        until(&mut app, "the tree's file after the wheel moved the selection", |a| !screen(a).contains("a file outside the tree"));
        ctrl_click(&mut app, &dir, &outside, 1);
        app.back_to_editor();
        assert_eq!(app.tree().map(|t| t.wanted() == t.selection()), Some(true), "Back to editor gives the preview back to the selection");
        ctrl_click(&mut app, &dir, &outside, 1);
        screen(&mut app);
        let rows_at = app.view.tree_rect.expect("the tree is drawn");
        app.open_context_menu(rows_at.x + 4, rows_at.y + 1);
        assert_eq!(app.tree().map(|t| (t.aside().is_none(), t.wanted() == t.selection())), Some((true, true)), "a right click that selects another row gives the preview back to it");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&away);
    }

    /// A block whose only editor is wider than the tab, its tree on `a.txt`, and a folder beside the tree's holding `c.txt`
    /// (101 lines, "a file outside the tree" first), Ctrl+clicked so the preview shows it set aside.
    fn aside_shown(tag: &str) -> (App, PathBuf, PathBuf, std::os::unix::net::UnixStream, std::os::unix::net::UnixStream) {
        let (mut app, dir, w, e) = block_with_an_editor(tag);
        std::fs::write(dir.join("a.txt"), "the tree's own file\n").unwrap();
        std::fs::write(dir.join("b.txt"), "the second file\n").unwrap();
        let away = dir.with_extension("away");
        std::fs::create_dir_all(&away).unwrap();
        let body: String = std::iter::once("a file outside the tree\n".to_string()).chain((2..=101).map(|i| format!("line {i}\n"))).collect();
        std::fs::write(away.join("c.txt"), body).unwrap();
        app.spaces[0].tabs[0].isolation_new = Some(crate::policy::Isolation { files: crate::policy::Files::Folder, ..Default::default() });
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, &format!("../{}/c.txt", away.file_name().unwrap().to_string_lossy()), 1);
        assert_eq!((app.focus, app.tree().map(crate::tree::Tree::in_preview)), (Focus::Tree, Some(true)), "the Ctrl+click gave the keys to the preview");
        until(&mut app, "the file set aside in the preview", |a| screen(a).contains("a file outside the tree"));
        (app, dir, away.canonicalize().unwrap(), w, e)
    }

    #[test]
    fn a_file_set_aside_gives_way_to_a_search_result_and_to_show_changes() {
        let (mut app, dir, away, _w, _e) = aside_shown("aside-moves");
        let hit = crate::find::Outcome::Act(crate::find::Target::File(dir.join("b.txt")), "b.txt".into());
        app.overlay = app.find_outcome(crate::find::Find::new(), hit);
        until(&mut app, "the search result in the preview", |a| screen(a).contains("the second file"));
        assert!(app.tree().unwrap().aside().is_none(), "Search's File result selected b.txt: the preview follows it");
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, &format!("../{}/c.txt", away.file_name().unwrap().to_string_lossy()), 1);
        until(&mut app, "the file set aside again", |a| screen(a).contains("a file outside the tree"));
        app.run_action(Action::TreeView, &MenuCtx::Tree(dir.join("a.txt")));
        assert_eq!(app.tree().map(|t| (t.view(), t.aside().is_none())), Some((crate::tree::View::Changes, true)), "Show changes moves the tree: the preview follows it");
        until(&mut app, "the file set aside gone", |a| !screen(a).contains("a file outside the tree"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&away);
    }

    #[test]
    fn a_file_set_aside_scrolls_and_its_menu_is_only_over_the_preview() {
        let (mut app, dir, away, _w, _e) = aside_shown("aside-scroll");
        assert!(screen(&mut app).contains("line 1 of 102"));
        app.focus = Focus::Tree;
        app.tree_mut().unwrap().show_preview();
        press(&mut app, KeyCode::Down);
        assert!(screen(&mut app).contains("line 2 of 102"), "Down moves it a line");
        press(&mut app, KeyCode::PageDown);
        let s = screen(&mut app);
        assert!(!s.contains("line 2 of 102") && s.contains(" of 102"), "Page Down moves it a page:\n{s}");
        let p = app.view.preview_rect.expect("the preview is drawn");
        let before = screen(&mut app);
        app.mouse(crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::ScrollDown, column: p.x + 2, row: p.y + 3, modifiers: KeyModifiers::NONE }, app.screen);
        let after = screen(&mut app);
        let foot = |s: &str| s.lines().find(|l| l.contains(" of 102")).map(str::to_string);
        assert_ne!(foot(&before), foot(&after), "the wheel moves it");
        let rows_at = app.view.tree_rect.expect("the tree is drawn");
        app.open_context_menu(rows_at.x + 2, rows_at.bottom() - 1);
        let Overlay::Menu(_, MenuCtx::Tree(p_for)) = std::mem::replace(&mut app.overlay, Overlay::None) else { panic!("a menu") };
        assert_ne!(p_for, away.join("c.txt"), "below the rows the menu is the folder's, not the file set aside");
        assert_eq!(app.tree().unwrap().aside(), Some(away.join("c.txt").as_path()), "and the preview keeps it");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&away);
    }

    /// Where `name` is drawn in the tree's rows.
    fn row_of(app: &mut App, name: &str) -> (u16, u16) {
        let s = screen(app);
        let r = app.view.tree_rect.expect("the tree is drawn");
        let y = (r.y..r.bottom()).find(|&y| s.lines().nth(y as usize).is_some_and(|l| l.chars().skip(r.x as usize).take(r.width as usize).collect::<String>().contains(name))).expect("the row");
        (r.x + 4, y)
    }

    #[test]
    fn a_file_set_aside_ends_when_the_keys_go_to_the_rows_and_never_comes_back() {
        let (mut app, dir, away, _w, _e) = aside_shown("aside-ends");
        let outside = format!("../{}/c.txt", away.file_name().unwrap().to_string_lossy());
        let shows_the_tree_s = |a: &mut App| {
            let s = screen(a);
            s.contains("the tree's own file") && !s.contains("a file outside the tree")
        };
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        until(&mut app, "the tree's file after Tab and Tab back", shows_the_tree_s);
        assert!(app.tree().unwrap().in_preview());
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, &outside, 1);
        until(&mut app, "the file set aside again", |a| screen(a).contains("a file outside the tree"));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        until(&mut app, "the tree's file after Enter on it", shows_the_tree_s);
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, &outside, 1);
        until(&mut app, "the file set aside once more", |a| screen(a).contains("a file outside the tree"));
        let row = row_of(&mut app, "a.txt");
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), row);
        mouse_at(&mut app, crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left), row);
        let p = app.view.preview_rect.expect("the preview is drawn");
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (p.x + 2, p.y + 4));
        mouse_at(&mut app, crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left), (p.x + 2, p.y + 4));
        until(&mut app, "the tree's file after a click on its row and one in the preview", shows_the_tree_s);
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, &outside, 1);
        until(&mut app, "the file set aside for the right click", |a| screen(a).contains("a file outside the tree"));
        // No frame between the acts, so the frame's backstop cannot stand in for the right click's own.
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right), row);
        app.overlay = Overlay::None;
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (p.x + 2, p.y + 4));
        mouse_at(&mut app, crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left), (p.x + 2, p.y + 4));
        assert!(app.tree().unwrap().aside().is_none(), "a right click on the selected row ends the file set aside");
        until(&mut app, "the tree's file after a right click on its row and a click in the preview", shows_the_tree_s);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&away);
    }

    #[test]
    fn control_click_on_path_and_line_scrolls_the_preview_to_that_line_inside_the_tree_or_outside_it() {
        let (mut app, dir, away, _w, _e) = aside_shown("aside-line");
        let rows: String = (1..=100).map(|i| format!("row {i}\n")).collect();
        std::fs::write(dir.join("long.txt"), rows).unwrap();
        app.tree_mut().unwrap().reload();
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, &format!("../{}/c.txt:60", away.file_name().unwrap().to_string_lossy()), 1);
        until(&mut app, "the file set aside at its line", |a| { let s = screen(a); s.contains("line 60") && !s.contains("line 1 of 102") });
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, "./long.txt:70", 1);
        assert_eq!(app.tree().unwrap().selected_file(), Some(dir.join("long.txt").as_path()));
        until(&mut app, "the tree's file at its line", |a| { let s = screen(a); s.contains("row 70") && !s.contains("line 1 of 101") });
        app.focus = Focus::Tree;
        app.tree_mut().unwrap().show_rows();
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.tree().unwrap().selected_file(), Some(dir.join("long.txt").as_path()));
        until(&mut app, "the tree's file from its top once the selection left it", |a| screen(a).contains("line 1 of 101"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&away);
    }

    #[test]
    fn control_click_through_a_linked_folder_and_back_up_takes_the_file_it_really_names() {
        let (mut app, dir, _w, _e) = block_with_an_editor("aside-dotdot");
        std::fs::write(dir.join("a.txt"), "the tree's own file\n").unwrap();
        let shared = dir.with_extension("shared");
        std::fs::create_dir_all(shared.join("inner")).unwrap();
        std::fs::write(shared.join("a.txt"), "the shared file\n").unwrap();
        std::os::unix::fs::symlink(shared.join("inner"), dir.join("docs")).unwrap();
        app.spaces[0].tabs[0].isolation_new = Some(crate::policy::Isolation { files: crate::policy::Files::Folder, ..Default::default() });
        app.tree_mut().unwrap().reload();
        app.tree_mut().unwrap().select_path(&dir.join("docs"));
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, "docs/../a.txt", 1);
        until(&mut app, "the file docs/.. really names", |a| screen(a).contains("the shared file"));
        assert_eq!(app.tree().map(|t| (t.selection().map(|w| w.path), t.aside().map(std::path::Path::to_path_buf))), Some((Some(dir.join("docs")), Some(shared.canonicalize().unwrap().join("a.txt")))), "not the tree's a.txt");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&shared);
    }

    #[test]
    fn a_file_set_aside_gets_its_built_in_view_but_no_plugin_hears_of_it_nor_lists_items_for_it() {
        crate::session::tests::with_temp_state_dir("aside-plugins", || {
            let pdir = crate::paths::state_root().join("plugins/viewer");
            std::fs::create_dir_all(&pdir).unwrap();
            let m = serde_json::json!({
                "name": "viewer", "title": "V", "exec": { "command": "sh", "args": ["x.sh"] },
                "events": ["preview_request", "command"], "previews": [{ "extensions": ["xyz"] }],
                "commands": [{ "id": "f", "title": "File thing", "where": "file" }]
            });
            std::fs::write(pdir.join("plugin.json"), m.to_string()).unwrap();
            crate::agents::reload();
            let (mut app, dir) = tree_on("aside-plugins", &[("a.txt", "x")]);
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            let away = dir.with_extension("away");
            std::fs::create_dir_all(&away).unwrap();
            std::fs::write(away.join("o.xyz"), "plain xyz").unwrap();
            std::fs::write(away.join("o.md"), "# a heading\n").unwrap();
            app.builtins = true;
            app.toggle_tree();
            app.tree_mut().unwrap().reload();
            app.tree_mut().unwrap().select_path(&dir.join("sub"));
            screen(&mut app);
            let asked = |app: &mut App, file: &std::path::Path| {
                app.tree_mut().unwrap().set_aside(Some(file.to_path_buf()), None);
                screen(app);
                app.files().and_then(|f| f.asked.as_ref()).map(|a| a.by.clone())
            };
            assert_eq!(asked(&mut app, &away.join("o.xyz")), None, "no preview_request for a file set aside");
            assert_eq!(asked(&mut app, &away.join("o.md")), Some((false, "previews".to_string())), "its built-in view still shows");
            let things = |o: Overlay| rows(o).into_iter().filter(|l| l.ends_with("thing")).collect::<Vec<_>>();
            assert_eq!(things(app.tree_menu(away.join("o.md"), false, (1, 1))), Vec::<String>::new(), "no plugin items for the file set aside");
            assert_eq!(things(app.tree_menu(dir.join("a.txt"), false, (1, 1))), ["File thing"], "a row of the tree keeps them");
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&away);
            crate::agents::reload();
        });
    }

    #[test]
    fn control_click_in_a_tab_set_to_another_account_with_no_editor_leaves_the_closed_block_closed_and_says_why() {
        let (mut app, dir, _w, _e) = block_with_an_editor("ctrl-click-account");
        app.spaces[0].files.editors.remove(5);
        app.close_tree();
        app.spaces[0].tabs[0].isolation_new = Some(crate::policy::Isolation { files: crate::policy::Files::Account("someone".into()), network: crate::policy::Network::None });
        app.focus = Focus::Panes;
        ctrl_click(&mut app, &dir, "./a.txt:2", 1);
        assert!(app.tree().is_none(), "the block stays closed");
        assert_eq!(app.notice.as_deref(), Some("Open in editor: not in a tab set to another account"));
        assert_eq!((app.next_id, app.focus, app.to_system().len()), (10, Focus::Panes, 0), "nothing started, the keys stay, nothing went to the system");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enter_on_the_file_the_block_s_editor_shows_gives_it_the_keys_and_starts_nothing() {
        let (mut app, dir, _w, _e) = block_with_an_editor("open-shown");
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        let mut vim = app.fake_vim(5);
        app.spaces[0].files.editors.shown.insert(5, dir.join("a.txt"));
        app.set_tree_zoom(true);
        screen(&mut app);
        press(&mut app, KeyCode::Enter);
        sorted(&mut app);
        assert_eq!((app.focus, app.key_pane(), app.tree_zoom()), (Focus::Content, Some(5), false), "the keys, out of full screen");
        assert_eq!(app.next_id, 10, "nothing started");
        assert_eq!(vim_calls(&mut vim), [vim_call(&dir.join("a.txt"), 0, 1)], "the editor only goes to its window");
        assert_eq!(app.chosen(), [dir.join("a.txt")], "an explicit open is a file chosen");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_picture_selected_shows_over_the_block_s_editor_which_keeps_its_size_and_gives_up_keys_and_mouse() {
        let (mut app, dir, _w, _e) = block_with_an_editor("select-over");
        std::fs::write(dir.join("pic.png"), png_head()).unwrap();
        app.graphics = true;
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        let _vim = app.fake_vim(5);
        screen(&mut app);
        let slot = app.view.content_rect.expect("the editor shows");
        let size = app.pane(5).map(|p| (p.pty.cols, p.pty.rows));
        press(&mut app, KeyCode::Down);
        assert!(app.files().unwrap().over);
        app.focus = Focus::Content;
        app.sync_tree();
        assert_eq!(app.focus, Focus::Tree, "the keys leave an editor no one sees");
        until(&mut app, "the picture", |a| {
            a.sync_tree();
            a.tree().and_then(|t| t.shown_preview()).is_some_and(|p| p.path.ends_with("pic.png"))
        });
        let (_, out) = frame(&mut app);
        assert_eq!((app.focus, app.view.content_rect), (Focus::Tree, None), "the keys leave an editor no one sees");
        assert!(app.view.preview_rect.is_some_and(|p| p.intersects(slot)), "the preview in its place");
        assert!(!app.view.hits.panes.iter().any(|h| h.id == 5), "the mouse cannot reach it");
        assert_eq!(app.pane(5).map(|p| (p.pty.cols, p.pty.rows)), size, "it keeps its size");
        assert!(String::from_utf8_lossy(&out).contains("\x1b_Ga=T"), "the picture is sent");
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (slot.x + 2, slot.y + 3));
        assert_ne!(app.key_pane(), Some(5), "a click there is the preview's");
        app.focus = Focus::Tree;
        app.tree_mut().unwrap().show_rows();
        press(&mut app, KeyCode::Up);
        previewed(&mut app, "the text file selected");
        let (_, out) = frame(&mut app);
        assert_eq!(out, crate::preview::clear_image_bytes(1), "a text file in the preview: the picture is deleted");
        assert_eq!(app.view.content_rect, None, "a text file selected shows in the preview too, over the editor");
        app.back_to_editor();
        frame(&mut app);
        assert_eq!(app.view.content_rect, Some(slot));
        assert!(app.view.hits.panes.iter().any(|h| h.id == 5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_with_unsaved_changes_in_the_block_s_editors_carry_a_pencil_in_the_tree() {
        let (mut app, dir, _w, _e) = block_with_an_editor("pencil");
        std::fs::write(dir.join("b.txt"), "y").unwrap();
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        app.spaces[0].files.editors.opened.insert(5, [dir.join("a.txt"), dir.join("b.txt")].into());
        assert!(!screen(&mut app).contains('✎'), "open alone is no mark");
        app.spaces[0].files.editors.modified.insert(5, [dir.join("a.txt")].into());
        let shown = screen(&mut app);
        let row = |name: &str| shown.lines().find(|l| l.contains(name)).unwrap_or_default().to_string();
        assert!(row("a.txt").contains("a.txt ✎"), "{shown}");
        assert!(!row("b.txt").contains('✎'), "{shown}");
        app.spaces[0].files.editors.remove(5);
        assert!(!screen(&mut app).contains('✎'), "it goes with its editor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_nerds_editor_chosen_a_block_editor_left_under_the_preview_says_whose_pencils_those_are() {
        let (mut app, dir, _w, _e) = block_with_an_editor("pencil-note");
        let note = "An editor pane of this block has unsaved changes in 1 file";
        app.tree_mut().unwrap().select_path(&dir.join("a.txt"));
        app.spaces[0].files.over = true;
        app.spaces[0].files.editors.modified.insert(5, [dir.join("a.txt")].into());
        assert!(!screen(&mut app).replace('\n', " ").contains(note), "its own editor chosen: the marks need no word");
        app.cfg.editor = String::new();
        let shown = screen(&mut app);
        assert!(shown.contains("An editor pane of this block"), "{shown}");
        assert!(shown.contains("a.txt ✎"), "{shown}");
        app.spaces[0].files.editors.modified.clear();
        assert!(!screen(&mut app).contains("An editor pane of this block"), "nothing unsaved in it: no line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_block_editor_is_in_neither_the_sidebar_nor_search() {
        let (mut app, dir, _w, _e) = block_with_an_editor("block-unlisted");
        let (second, _s) = socket_pane(&app, 2);
        let t = &mut app.spaces[0].tabs[0];
        t.layout.split(Dir::Horizontal, 2);
        t.panes.insert(2, second);
        app.pane_mut(1).unwrap().label = Some("tabpane".into());
        app.pane_mut(5).unwrap().label = Some("blockeditor".into());
        app.sidebar = true;
        let shown = screen(&mut app);
        let listed: Vec<PaneId> = app.view.hits.sidebar_rows.iter().map(|(_, id)| *id).collect();
        assert!(listed.contains(&1) && !listed.contains(&5), "{listed:?}\n{shown}");
        app.overlay = app.find_overlay();
        let shown = screen(&mut app);
        assert!(shown.contains("tabpane") && !shown.contains("blockeditor"), "{shown}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shift_option_and_sideways_walk_the_areas_in_their_order_on_either_side() {
        for files_first in [false, true] {
            let (mut app, dir, _w, _e) = block_with_an_editor(&format!("block-arrows-{files_first}"));
            app.cfg.layout = if files_first { crate::config::Order::files_first() } else { Default::default() };
            screen(&mut app);
            let (out, back) = if files_first { (KeyCode::Left, KeyCode::Right) } else { (KeyCode::Right, KeyCode::Left) };
            let rows_have_keys = |app: &App| app.focus == Focus::Tree && !app.tree().unwrap().in_preview();
            // The rows are left of the content on either side, so left of the panes the content comes first.
            let near_is_rows = |app: &App, near: bool| (near != files_first) == rows_have_keys(app);
            app.focus = Focus::Panes;
            app.key(shift_alt(out));
            assert!(near_is_rows(&app, true) && (!files_first || app.focus == Focus::Content), "{files_first}: the half beside the panes");
            app.key(shift_alt(out));
            assert!(near_is_rows(&app, false) && (files_first || app.focus == Focus::Content), "{files_first}: the half at the outer edge");
            app.key(shift_alt(back));
            assert!(near_is_rows(&app, true), "{files_first}: back to the half beside the panes");
            app.key(shift_alt(back));
            assert_eq!(app.focus, Focus::Panes, "{files_first}");
            app.focus = Focus::Content;
            if files_first {
                app.tree_mut().unwrap().show_rows();
                app.focus = Focus::Tree;
            }
            app.key(shift_alt(out));
            assert!(if files_first { app.focus == Focus::Sidebar } else { app.focus == Focus::Content }, "{files_first}: the sidebar, or the screen's edge");
            app.key(shift_alt(KeyCode::Right));
            assert!(if files_first { rows_have_keys(&app) } else { app.focus == Focus::Content }, "{files_first}: from the sidebar, the rows beside it, or the edge again");

            // The preview in place of the editor: the same order, the rows' arrows no longer the wrong way round.
            app.spaces[0].files.editors.remove(5);
            screen(&mut app);
            app.focus = Focus::Panes;
            app.key(shift_alt(out));
            assert!(app.focus == Focus::Tree && near_is_rows(&app, true), "{files_first}: the half beside the panes");
            app.key(shift_alt(out));
            assert!(app.focus == Focus::Tree && near_is_rows(&app, false), "{files_first}: the half at the outer edge");
            app.key(shift_alt(back));
            assert!(app.focus == Focus::Tree && near_is_rows(&app, true), "{files_first}: and back");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn the_tree_folds_to_its_strip_by_its_menu_and_the_strip_shows_the_hand_and_unfolds_it() {
        let (mut app, dir, _w, _e) = block_with_an_editor("block-fold");
        app.spaces[0].files.editors.remove(5);
        let file = dir.join("a.txt");
        screen(&mut app);
        assert!(rows(app.tree_menu(file.clone(), false, (1, 1))).contains(&"Fold file tree".to_string()));
        app.overlay = app.run_action(Action::TreeFold, &MenuCtx::Tree(file.clone()));
        assert!(app.spaces[0].files.folded && app.tree().unwrap().in_preview(), "folded, and the keys left the rows for the preview");
        let shown = screen(&mut app);
        let pair = app.view.tree_frame.unwrap();
        let x = pair.x + 2;
        assert!(shown.lines().any(|l| l.chars().nth(x as usize) == Some('\u{203a}')), "the strip at the block's left: {shown}");
        assert!(app.view.tree_rect.is_none() && app.view.preview_rect.is_some_and(|p| p.x == x + 2 && p.right() + 2 == pair.right()), "the content takes the block");
        assert_eq!(app.pointer_at(app.screen, x, pair.y + 2), crate::pointer::POINTER, "the whole strip answers a click");
        assert!(rows(app.tree_menu(file.clone(), false, (1, 1))).contains(&"Unfold file tree".to_string()));

        // Folded, the block's edge drags the content's width.
        let edge = app.view.hits.tree_divider.unwrap();
        assert_eq!((edge.x, app.pointer_at(app.screen, edge.x, edge.y + 3)), (pair.x, crate::pointer::EW.to_string()));
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (edge.x, edge.y + 3));
        mouse_at(&mut app, crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left), (edge.x - 10, edge.y + 3));
        mouse_at(&mut app, crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left), (edge.x - 10, edge.y + 3));
        assert_eq!((app.cfg.content_width, app.cfg.tree_width), (70, 34), "the content grows toward the panes");
        app.cfg_save_pending = None;
        // back to a width this window has room for unfolded
        app.cfg.content_width = 60;
        screen(&mut app);

        let strip = app.view.tree_frame.unwrap().x + 2;
        mouse_at(&mut app, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), (strip, pair.y + 3));
        assert!(!app.spaces[0].files.folded, "a click on the strip unfolds it");
        screen(&mut app);
        assert!(app.view.tree_rect.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_window_too_narrow_for_the_whole_block_folds_the_tree_and_says_so_when_asked_to_unfold() {
        let (mut app, dir, _w, _e) = block_with_an_editor("block-narrow");
        app.screen = Rect::new(0, 0, 140, 40);
        app.focus = Focus::Tree;
        let a = crate::ui::areas(&app, app.screen);
        assert!(a.shape.folded && !app.spaces[0].files.folded, "folded for room, not by choice");
        assert!(a.panes.width >= crate::ui::PANES_MIN && a.content.is_some_and(|c| c.width == app.cfg.content_width), "{a:?}", a = (a.panes, a.content));
        app.sync_tree();
        assert_eq!(app.focus, Focus::Content, "the rows are out of sight: the editor has the keys");
        app.fold_tree(false);
        assert_eq!(app.toast.as_deref(), Some("the window is too narrow for the file tree"));
        app.screen = Rect::new(0, 0, 160, 40);
        assert!(!crate::ui::areas(&app, app.screen).shape.folded, "a wider window shows it whole");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tab_bar_and_the_sidebar_stay_where_they_are_whichever_side_the_block_takes() {
        let mut tabs = Vec::new();
        for files_first in [false, true] {
            let (mut app, dir, _w, _e) = block_with_an_editor(&format!("block-side-{files_first}"));
            app.cfg.layout = if files_first { crate::config::Order::files_first() } else { Default::default() };
            let shown = screen(&mut app);
            let a = crate::ui::areas(&app, app.screen);
            let (pair, panes) = (a.pair.unwrap(), a.panes);
            if files_first {
                assert!(pair.x == a.main.x && panes.x == pair.right() + 1 && panes.right() == a.main.right(), "{pair:?} {panes:?}");
                let tree = app.view.tree_rect.unwrap();
                assert!(tree.x == pair.x + 2 && app.view.content_rect.unwrap().right() + 2 == pair.right(), "the tree is left of the content here too");
                assert_eq!(app.view.hits.tree_divider.map(|d| d.x), Some(pair.right() - 1), "the edge facing the panes drags");
            } else {
                assert!(pair.right() == a.main.right() && panes.x == a.main.x && panes.right() + 1 == pair.x);
            }
            tabs.push((app.view.hits.tabs.first().map(|(r, _)| *r), a.sidebar, shown.lines().next().map(str::to_string)));
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert_eq!(tabs[0], tabs[1], "the top row and the sidebar never move");
    }

    #[test]
    fn beside_the_preview_a_narrow_window_keeps_the_tree_with_its_preview_under_it_as_before() {
        // As 1.0 drew them with the sidebar: (width, the frame, the rows, the preview); the panes take the rest.
        let before = [
            (80, None, None, None),
            (120, Some(Rect::new(82, 2, 38, 28)), Some(Rect::new(84, 3, 34, 14)), Some(Rect::new(84, 18, 34, 9))),
            (140, Some(Rect::new(102, 2, 38, 28)), Some(Rect::new(104, 3, 34, 14)), Some(Rect::new(104, 18, 34, 9))),
        ];
        for (w, frame, rows, preview) in before {
            let (mut app, dir) = tree_on(&format!("narrow-preview-{w}"), &[("a.txt", "hello\nworld\n")]);
            app.screen = Rect::new(0, 0, w, 30);
            let pane = agent_pane(&app, 1, Default::default());
            app.spaces[0].tabs.push(Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, pane)]), isolation_new: None });
            app.toggle_tree();
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 30)).unwrap();
            app.sync_tree();
            term.draw(|f| _ = crate::ui::frame(f, &mut app)).unwrap();
            let v = &app.view;
            assert_eq!((v.tree_frame, v.tree_rect, v.preview_rect, v.content_rect), (frame, rows, preview, None), "{w} columns");
            let a = crate::ui::areas(&app, app.screen);
            assert_eq!(a.panes.width, w - 35 - frame.map_or(0, |f| f.width + 1), "{w}: the panes as wide as before");
            assert!(!a.shape.folded, "{w}: never folded for room beside the preview");
            if rows.is_some() {
                app.focus = Focus::Panes;
                app.key(shift_alt(KeyCode::Right));
                assert!(app.focus == Focus::Tree && !app.tree().unwrap().in_preview(), "{w}: the rows are reachable");
                app.fold_tree(false);
                assert_eq!(app.toast, None, "{w}: nothing to say");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn folding_the_tree_beside_the_preview_never_takes_room_from_the_panes() {
        for w in [100u16, 120, 140, 160, 200] {
            let (mut app, dir) = tree_on(&format!("fold-room-{w}"), &[("a.txt", "hello\n")]);
            app.screen = Rect::new(0, 0, w, 30);
            let pane = agent_pane(&app, 1, Default::default());
            app.spaces[0].tabs.push(Tab { name: None, layout: Layout::new(1), panes: HashMap::from([(1, pane)]), isolation_new: None });
            app.toggle_tree();
            let open = crate::ui::areas(&app, app.screen);
            app.spaces[0].files.folded = true;
            let folded = crate::ui::areas(&app, app.screen);
            assert!(folded.shape.folded, "{w}: folded");
            assert!(folded.panes.width >= open.panes.width, "{w}: the panes keep their room: {} then {}", open.panes.width, folded.panes.width);
            if w <= 140 {
                assert_eq!(folded.pair.map(|p| p.width), open.pair.map(|p| p.width), "{w}: the preview takes the tree's room in the block");
            }
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 30)).unwrap();
            app.sync_tree();
            term.draw(|f| _ = crate::ui::frame(f, &mut app)).unwrap();
            let (pair, preview) = (app.view.tree_frame.unwrap(), app.view.preview_rect.unwrap());
            assert!(preview.x == pair.x + 4 && preview.right() + 2 == pair.right(), "{w}: the preview fills the folded block: {preview:?} in {pair:?}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn an_editor_the_window_has_no_room_to_show_takes_no_keys() {
        let (mut app, dir, mut work, mut editor) = block_with_an_editor("block-no-room");
        app.focus = Focus::Content;
        app.screen = Rect::new(0, 0, 80, 40);
        assert!(app.block_shows_editor() && crate::ui::areas(&app, app.screen).content.is_none(), "the block gave way");
        app.sync_tree();
        assert_eq!(app.focus, Focus::Panes, "the keys went back to the panes");
        app.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!((written(&mut work), written(&mut editor)), (b"q".to_vec(), Vec::new()), "the hidden editor gets nothing");
        app.screen = Rect::new(0, 0, 160, 40);
        app.focus = Focus::Content;
        app.sync_tree();
        assert_eq!(app.focus, Focus::Content, "an editor on screen keeps them");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_block_editor_s_menu_has_no_messages_and_no_plugins_and_a_plugin_never_hears_of_it() {
        crate::session::tests::with_temp_state_dir("block-menu", || {
            let plug = crate::paths::state_root().join("plugins/menuplug");
            std::fs::create_dir_all(&plug).unwrap();
            let m = serde_json::json!({
                "name": "menuplug", "title": "M",
                "exec": { "command": "sh", "args": ["x.sh"] },
                "commands": [{ "id": "p", "title": "Pane thing", "where": "pane" }],
                "events": ["command"]
            });
            std::fs::write(plug.join("plugin.json"), m.to_string()).unwrap();
            crate::agents::reload();
            let (mut app, dir, _w, _e) = block_with_an_editor("block-menu");
            let mail = ["Send message…", "Show inbox…", "Who can write here…", "Where it can write…", "Install the hook for exact delivery", "Pane thing"];
            let has = |menu: &[String], label: &str| menu.iter().any(|r| r.trim_start_matches('~').starts_with(label));
            let tab = rows(app.pane_menu(1, (1, 1)));
            assert!(["Send message…", "Show inbox…", "Pane thing"].iter().all(|l| has(&tab, l)), "a tab's pane keeps them: {tab:?}");
            let block = rows(app.pane_menu(5, (1, 1)));
            assert!(mail.iter().all(|l| !has(&block, l)), "{block:?}");
            assert!(!has(&block, "Isolation…") && has(&block, "Rename pane…") && has(&block, "Close pane…"), "{block:?}");
            let Overlay::Prompt(p, _) = app.run_action(Action::RenamePane, &MenuCtx::Pane(5)) else { panic!("a prompt") };
            assert!(p.note.is_empty(), "no promise of messages");
            let Overlay::Prompt(p, _) = app.run_action(Action::RenamePane, &MenuCtx::Pane(1)) else { panic!("a prompt") };
            assert!(!p.note.is_empty());
            let n = crate::plugins::menu_number("menuplug", "p").unwrap();
            app.notice = None;
            app.run_action(Action::Plugin(n), &MenuCtx::Pane(5));
            assert_eq!(app.notice, None, "nothing was sent for a block editor");
            app.run_action(Action::Plugin(n), &MenuCtx::Pane(1));
            assert_eq!(app.notice.as_deref(), Some(crate::plugins::OLD_BROKER), "a tab's pane's command is tried");
            std::fs::remove_dir_all(&plug).unwrap();
            crate::agents::reload();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn the_tree_s_edge_and_seam_drag_the_right_widths_on_the_left_too() {
        let (mut app, dir, _w, _e) = block_with_an_editor("block-left-drag");
        app.spaces[0].files.editors.remove(5);
        app.cfg.layout = crate::config::Order::files_first();
        screen(&mut app);
        let drag = |app: &mut App, from: u16, to: u16, y: u16| {
            use crossterm::event::{MouseButton, MouseEventKind};
            mouse_at(app, MouseEventKind::Down(MouseButton::Left), (from, y));
            mouse_at(app, MouseEventKind::Drag(MouseButton::Left), (to, y));
            mouse_at(app, MouseEventKind::Up(MouseButton::Left), (to, y));
            let _ = screen(app);
        };
        let edge = app.view.hits.tree_divider.unwrap();
        drag(&mut app, edge.x, edge.x + 6, edge.y + 3);
        assert_eq!((app.cfg.tree_width, app.cfg.content_width), (34, 66), "outward, the content beside the edge grows and the tree keeps its width");
        let seam = app.view.hits.preview_divider.unwrap();
        drag(&mut app, seam.x, seam.x - 4, seam.y + 3);
        assert_eq!((app.cfg.tree_width, app.cfg.content_width), (30, 70), "the seam trades the halves' widths");
        app.cfg_save_pending = None;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A pane on screen: border, interior, and space for text.
pub struct PaneGeometry {
    pub id: PaneId,
    pub rect: Rect,
    pub inner: Rect,
    pub text: Rect,
    /// Offset and how many lines above, if a scrollbar is needed.
    pub scrollbar: Option<(usize, usize)>,
}

#[cfg(test)]
mod theme_tests {
    use crate::config::ThemeMode;
    use crate::render::Theme;

    #[test]
    fn the_terminal_background_follows_the_theme() {
        // derived from the theme, so re-picking a palette does not have to be repeated here
        fn osc11(t: Theme) -> String {
            let ratatui::style::Color::Rgb(r, g, b) = t.ground else { panic!("ground is not an exact color") };
            format!("\x1b]11;#{r:02x}{g:02x}{b:02x}\x07")
        }
        let mut app = super::App::new(crate::config::Config::default());
        app.to_client.clear();
        app.apply_theme();
        assert!(String::from_utf8_lossy(&app.to_client).contains(&osc11(Theme::dark())), "dark ground");
        app.cfg.theme = ThemeMode::Light;
        app.to_client.clear();
        app.apply_theme();
        assert!(String::from_utf8_lossy(&app.to_client).contains(&osc11(Theme::light())), "light ground");
    }

    #[test]
    fn auto_follows_the_appearance_and_falls_back_to_dark() {
        let ground = |m, d| {
            let cfg = crate::config::Config { theme: m, ..Default::default() };
            crate::render::pick_theme(&cfg, d).0.ground
        };
        assert_eq!(ground(ThemeMode::Auto, Some(false)), Theme::light().ground);
        assert_eq!(ground(ThemeMode::Auto, Some(true)), Theme::dark().ground);
        assert_eq!(ground(ThemeMode::Auto, None), Theme::dark().ground, "unknown appearance");
        assert_eq!(ground(ThemeMode::Dark, Some(false)), Theme::dark().ground, "a fixed choice wins");
        assert_eq!(ground(ThemeMode::Light, Some(true)), Theme::light().ground);
    }
}

