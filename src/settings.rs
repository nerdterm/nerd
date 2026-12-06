//! Settings screen (`option+,`): no save button, the caller writes `Config` on [`SettingsOutcome::Changed`].

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use crate::config::{
    BorderMode, Config, ImageMode, PANE_GAP, CONTENT_WIDTH, PathStyle, Prefix, SCROLLBACK, SIDEBAR_WIDTH, TREE_WIDTH, ThemeMode,
    TmuxOffer,
};
use crate::render::Theme;

const SCROLLBACK_HINT: &str = "for panes opened after the change";
const CONFIG_HINT: &str = "colors, machines, plugins and security";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    Scrollbar,
    Clock,
    Battery,
    PaneBorder,
    SidebarWidth,
    TreeWidth,
    PaneGap,
    ContentWidth,
    Order,
    Editor,
    Scrollback,
    EditConfig,
    NotifySound,
    NotifyBell,
    RestoreScreens,
    Preview,
    Wrap,
    Images,
    Paths,
    Theme,
    Tmux,
    Prefix,
    Preset,
    Hook,
    Messaging,
    PanesStop,
    Topology,
    Accounts,
    ReleaseCheck,
}

const ROWS: &[(Option<&str>, &str, Item)] = &[
    (Some("Look"), "Theme", Item::Theme),
    (None, "Pane borders", Item::PaneBorder),
    (None, "Gap between panes", Item::PaneGap),
    (None, "Scrollbars", Item::Scrollbar),
    (None, "Clock in the top row", Item::Clock),
    (None, "Battery in the top row", Item::Battery),
    (Some("Layout"), "Sidebar width", Item::SidebarWidth),
    (None, "File tree width", Item::TreeWidth),
    (None, "Content width", Item::ContentWidth),
    (None, "Order", Item::Order),
    (Some("Files"), "File preview", Item::Preview),
    (None, "Wrap long lines", Item::Wrap),
    (None, "Images", Item::Images),
    (None, "Show paths", Item::Paths),
    (None, "Editor", Item::Editor),
    (Some("When an agent needs you"), "Play a sound", Item::NotifySound),
    (None, "Ring the terminal bell", Item::NotifyBell),
    (Some("Terminal"), "Inside tmux", Item::Tmux),
    (None, "tmux-style prefix", Item::Prefix),
    (None, "Terminal preset…", Item::Preset),
    (None, "History lines per pane", Item::Scrollback),
    (None, "Restore screens after a restart", Item::RestoreScreens),
    (Some("Messages"), "Messaging", Item::Messaging),
    (None, "Programs in panes may stop or update nerd", Item::PanesStop),
    (None, "Set up a topology…", Item::Topology),
    (None, "Accounts…", Item::Accounts),
    (Some("Updates"), "Check for new releases", Item::ReleaseCheck),
    (Some("Agents"), "Agent hooks", Item::Hook),
    (None, "Edit config.json…", Item::EditConfig),
];

/// Same order as docs/configuration.md.
const BORDERS: [BorderMode; 3] = [BorderMode::Always, BorderMode::Multiple, BorderMode::Never];

const IMAGES: [ImageMode; 3] = [ImageMode::Auto, ImageMode::Blocks, ImageMode::Off];

const THEMES: [ThemeMode; 3] = [ThemeMode::Auto, ThemeMode::Dark, ThemeMode::Light];

const TMUX: [TmuxOffer; 3] = [TmuxOffer::Ask, TmuxOffer::NewWindow, TmuxOffer::Stay];

const PREFIXES: [Prefix; 3] = [Prefix::Off, Prefix::CtrlB, Prefix::CtrlA];

const ORDER_PANES_FIRST: &str = "panes, files";
const ORDER_FILES_FIRST: &str = "files, panes";
/// The Editor row's value while config.json names none: the server picks.
const EDITOR_AUTOMATIC: &str = "automatic";
const EDITOR_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

/// The values of a row that shows all of them in the row (2 to 4), in the order the arrows go through them.
fn few(item: Item) -> Option<&'static [&'static str]> {
    Some(match item {
        Item::Theme => &["auto", "dark", "light"],
        Item::PaneBorder => &["always", "multiple", "never"],
        Item::Clock => &["off", "time", "date"],
        Item::Battery => &["off", "percent", "time"],
        Item::Paths => &["from home", "in full"],
        Item::Images => &["auto", "blocks", "off"],
        Item::Tmux => &["ask", "new window", "stay"],
        Item::Prefix => &["off", "⌃+B", "⌃+A"],
        Item::Order => &[ORDER_PANES_FIRST, ORDER_FILES_FIRST],
        _ => return None,
    })
}

/// What `EDITOR` and the usual folders hold of the editors nerd supports, as the words config.json's `editor` takes.
/// vi is not listed: on macOS it is vim, so a second name would be the same choice twice.
fn editors_found(env: Option<&str>, dirs: &[&std::path::Path]) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;
    let there = |p: &std::path::Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let mut out = Vec::new();
    if let Some(word) = env.and_then(|e| e.split_whitespace().next()) {
        let path = std::path::Path::new(word);
        let name = path.file_name().and_then(|n| n.to_str());
        let outside = path.parent().is_some_and(|d| d != std::path::Path::new("") && !dirs.contains(&d));
        if outside && matches!(name, Some("nvim" | "vim")) && there(path) {
            out.push(word.to_string());
        }
    }
    for name in ["nvim", "vim"] {
        if dirs.iter().any(|d| there(&d.join(name))) {
            out.push(name.to_string());
        }
    }
    out
}

/// The list under the Editor row: (shown, written) and the highlighted one.
struct List {
    choices: Vec<(String, String)>,
    at: usize,
}

#[derive(Clone, Copy)]
enum Hit {
    /// Value `.1` of the row `.0`.
    Value(usize, usize),
    Choice(usize),
}

#[derive(Debug, PartialEq)]
pub enum SettingsOutcome {
    None,
    Changed,
    Close,
    /// Agents not hooked before, or a hooked agent's changed resume line: the caller asks first.
    InstallHook,
    /// Agents already hooked: the caller asks before taking the hook out.
    RemoveHook,
    EditConfig,
    /// A Messages row: stored by the server through the app, never in config.json.
    Mail(crate::app::MailAction),
    Topology,
    Accounts,
    Preset,
    /// Check for new releases: stored per Mac by the app, never in config.json.
    ReleaseCheck(bool),
}

pub struct Settings {
    /// Index into [`ROWS`]; section headers aren't list rows and don't count.
    selected: usize,
    /// `draw()` only receives the theme, so the screen keeps its own copy of the values.
    cfg: Config,
    hook_installed: bool,
    /// A hooked agent's resume line changed since the person confirmed it.
    resume_changed: bool,
    /// The record of confirmed resume lines is there but could not be read.
    resume_unread: bool,
    /// An install error, red, under the list; without one the selected row's hint shows there.
    message: Option<(bool, String)>,
    /// The window is attached from inside a pane: agent hooks are not changed from it.
    pub inside: bool,
    scroll: crate::chrome::Scroll,
    /// The list open under the Editor row.
    list: Option<List>,
    /// What the last `draw` put under a click: a value in a row, a line of the list.
    hits: std::cell::RefCell<Vec<(Rect, Hit)>>,
}

/// One key this screen answers: the handler dispatches on these rows and the strip prints them.
pub struct Key {
    pub code: crossterm::event::KeyCode,
    /// Empty when the row is a second code for the row above.
    pub label: &'static str,
    pub word: &'static str,
    pub what: &'static str,
    act: fn(&mut Settings, &mut Config) -> SettingsOutcome,
}

pub const KEYS: &[Key] = &[
    Key { code: crossterm::event::KeyCode::Up, label: "↑↓", word: "", what: "up and down the settings",
          act: |s, _| { s.step(-1); SettingsOutcome::None } },
    Key { code: crossterm::event::KeyCode::Down, label: "", word: "", what: "up and down the settings",
          act: |s, _| { s.step(1); SettingsOutcome::None } },
    Key { code: crossterm::event::KeyCode::Left, label: "←→", word: "change", what: "change the selected setting",
          act: |s, cfg| s.apply(-1, cfg) },
    Key { code: crossterm::event::KeyCode::Right, label: "", word: "", what: "change the selected setting",
          act: |s, cfg| s.apply(1, cfg) },
    Key { code: crossterm::event::KeyCode::Enter, label: "enter", word: "change", what: "change the selected setting",
          act: |s, cfg| s.apply(1, cfg) },
    Key { code: crossterm::event::KeyCode::Char(' '), label: "", word: "", what: "change the selected setting",
          act: |s, cfg| s.apply(1, cfg) },
    Key { code: crossterm::event::KeyCode::Esc, label: "esc", word: "close", what: "close the screen",
          act: |_, _| SettingsOutcome::Close },
];

impl Settings {
    pub fn new(cfg: &Config) -> Self {
        let ask = crate::hook::first_installs();
        Self {
            selected: 0,
            cfg: cfg.clone(),
            hook_installed: crate::hook::is_installed(),
            resume_changed: !ask.relined().is_empty(),
            resume_unread: ask.unread,
            message: None,
            inside: false,
            scroll: Default::default(),
            list: None,
            hits: Default::default(),
        }
    }

    /// The window grows by the rows an error wraps onto, where the screen has them; a row's hint takes one row,
    /// so hovering never moves the rows.
    pub fn rect(&self, screen: Rect) -> Rect {
        let w = crate::chrome::WINDOW_W;
        let width = crate::chrome::fit(screen, w, 0).width.saturating_sub(4) as usize;
        let note = self.message.as_ref().map_or(1, |(_, t)| crate::menu::wrap(t, width).len().max(1));
        // the list, the message lines, the key strip
        crate::chrome::fit(screen, w, (self.lines().len() + note + hint_strip(width).len()) as u16)
    }

    /// The error under the list, else the selected row's hint.
    fn note(&self) -> Option<(bool, &str)> {
        self.message.as_ref().map(|(bad, t)| (*bad, t.as_str())).or(hint(ROWS[self.selected].2).map(|t| (false, t)))
    }

    /// Draws the panel; returns each setting's row and its index into `ROWS`.
    pub fn draw(&self, buf: &mut Buffer, screen: Rect, theme: &Theme) -> Vec<(Rect, usize)> {
        let mut rows = Vec::new();
        self.hits.borrow_mut().clear();
        let r = self.rect(screen).intersection(buf.area);
        if r.is_empty() {
            return rows;
        }
        crate::chrome::dialog(buf, r, Some("Settings"), theme.border_focus, theme, crate::chrome::Moat::All);
        let inner = crate::chrome::close_button(buf, r, theme);
        if inner.width == 0 || inner.height == 0 {
            return rows;
        }
        let width = inner.width as usize;
        let y = inner.y;

        // Carve off the bottom before the list, or a long list overwrites the hint.
        let mut bottom = crate::chrome::draw_hint(buf, inner, &hint_strip(width), theme).max(y);
        if let Some((is_error, text)) = self.note() {
            let color = if is_error { theme.bad } else { theme.faint };
            // The list keeps its rows: the note gets what is left beside them, at least one, cut at its end.
            let fits = (bottom.saturating_sub(y) as usize).saturating_sub(self.lines().len()).max(1);
            let mut said = crate::menu::wrap(text, width);
            if said.len() > fits {
                let rest = said.split_off(fits - 1).join(" ");
                said.push(crate::slots::fit(&rest, width));
            }
            for line in said.iter().rev() {
                if bottom <= y {
                    break;
                }
                bottom -= 1;
                buf.set_stringn(inner.x, bottom, line, width, Style::default().fg(color));
            }
        }

        // A screen shorter than the list scrolls so the selected row stays in view.
        let all = self.lines();
        let room = bottom.saturating_sub(y) as usize;
        let from = self.scroll.follow(self.line(&all), room, all.len());
        self.scroll.draw(buf, r, inner.bottom(), theme);
        for (y, line) in (y..).zip(all.iter().skip(from)) {
            if y >= bottom {
                break;
            }
            match *line {
                Line::Head(h) => buf.set_stringn(inner.x, y, h, width, Style::default().fg(theme.muted)).0,
                Line::Sep => buf.set_stringn(inner.x, y, "─".repeat(width), width, Style::default().fg(theme.border)).0,
                Line::Row(i) => {
                    let (_, label, item) = ROWS[i];
                    let row = Rect::new(inner.x, y, inner.width, 1);
                    buf.set_stringn(inner.x + 2, y, label, width.saturating_sub(2), Style::default().fg(theme.text));
                    let value = self.value(item);
                    let all_in_row = few(item).filter(|opts| {
                        let w = opts.iter().map(|o| o.chars().count()).sum::<usize>() + 3 * (opts.len() - 1);
                        inner.x as usize + 3 + label.chars().count() + w < inner.right() as usize
                    });
                    if let Some(opts) = all_in_row {
                        let w = opts.iter().map(|o| o.chars().count()).sum::<usize>() + 3 * (opts.len() - 1);
                        let mut x = inner.right() - w as u16;
                        for (j, o) in opts.iter().enumerate() {
                            if j > 0 {
                                buf.set_stringn(x, y, " · ", 3, Style::default().fg(theme.muted));
                                x += 3;
                            }
                            let n = o.chars().count() as u16;
                            let style = if *o == value { Style::default().fg(theme.text).add_modifier(ratatui::style::Modifier::BOLD) } else { Style::default().fg(theme.muted) };
                            buf.set_stringn(x, y, o, n as usize, style);
                            self.hits.borrow_mut().push((Rect::new(x, y, n, 1), Hit::Value(i, j)));
                            x += n;
                        }
                    } else {
                        let vw = value.chars().count() as u16;
                        let vx = inner.right().saturating_sub(vw);
                        if vx > inner.x + 2 {
                            buf.set_stringn(vx, y, &value, vw as usize, Style::default().fg(theme.muted));
                        }
                    }
                    if i == self.selected && self.list.is_none() {
                        buf.set_style(row, theme.cursor());
                    }
                    rows.push((row, i));
                    0
                }
                Line::Choice(j) => {
                    let row = Rect::new(inner.x, y, inner.width, 1);
                    if let Some(l) = &self.list {
                        let (shown, written) = &l.choices[j];
                        let mark = if *written == self.cfg.editor.trim() { "●" } else { " " };
                        buf.set_stringn(inner.x + 4, y, format!("{mark} {shown}"), width.saturating_sub(4), Style::default().fg(theme.text));
                        if j == l.at {
                            buf.set_style(row, theme.cursor());
                        }
                        self.hits.borrow_mut().push((row, Hit::Choice(j)));
                        rows.push((row, self.selected));
                    }
                    0
                }
            };
        }
        rows
    }

    pub fn key(&mut self, k: crossterm::event::KeyEvent, cfg: &mut Config) -> SettingsOutcome {
        // Settings has no text field, so every key here is a command.
        let k = crate::keys::normalize(k);
        if self.list.is_some() {
            let out = self.list_key(k.code, cfg);
            self.reveal();
            return out;
        }
        if let Some(i) = self.scroll.pick(k.code, self.selected, ROWS.len()) {
            self.selected = i;
            self.reveal();
            return SettingsOutcome::None;
        }
        let out = KEYS.iter()
            .find(|r| r.code == k.code)
            .map_or(SettingsOutcome::None, |r| (r.act)(self, cfg));
        self.reveal();
        out
    }

    /// `rows`: where the last frame's `draw` put them.
    pub fn mouse(&mut self, ev: crossterm::event::MouseEvent, screen: Rect, cfg: &mut Config, rows: &[(Rect, usize)]) -> SettingsOutcome {
        use crossterm::event::MouseEventKind::*;
        let at = row_at(rows, ev.column, ev.row);
        let hit = self.hits.borrow().iter().find(|(r, _)| r.contains((ev.column, ev.row).into())).map(|(_, h)| *h);
        match ev.kind {
            Moved => {
                match (&mut self.list, hit) {
                    (Some(l), Some(Hit::Choice(j))) => l.at = j,
                    (Some(_), _) => {}
                    (None, _) => {
                        if let Some(i) = at {
                            self.selected = i;
                        }
                    }
                }
                SettingsOutcome::None
            }
            Down(button) => {
                // As a context menu: while the list is open, a click off its lines only closes it.
                if self.list.is_some() {
                    if let (crossterm::event::MouseButton::Left, Some(Hit::Choice(j))) = (button, hit) {
                        return self.pick_editor(j, cfg);
                    }
                    self.list = None;
                    return SettingsOutcome::None;
                }
                let r = self.rect(screen);
                if !r.contains((ev.column, ev.row).into()) || crate::chrome::close_rect(r).contains((ev.column, ev.row).into()) {
                    return SettingsOutcome::Close;
                }
                let delta = match button {
                    crossterm::event::MouseButton::Left => 1,
                    crossterm::event::MouseButton::Right => -1,
                    _ => return SettingsOutcome::None,
                };
                if button == crossterm::event::MouseButton::Left && let Some(Hit::Value(i, j)) = hit {
                    self.selected = i;
                    return self.pick_value(j, cfg);
                }
                match at {
                    Some(i) => {
                        self.selected = i;
                        self.apply(delta, cfg)
                    }
                    None => SettingsOutcome::None,
                }
            }
            // As a context menu's: the wheel walks the open list's highlight.
            ScrollUp | ScrollDown if self.list.is_some() => {
                use crossterm::event::KeyCode;
                self.list_key(if ev.kind == ScrollUp { KeyCode::Up } else { KeyCode::Down }, cfg)
            }
            // A list longer than its room scrolls three lines a notch; one that fits walks the selection.
            ScrollUp | ScrollDown if !self.scroll.hides() => {
                self.list = None;
                self.step(if ev.kind == ScrollUp { -3 } else { 3 });
                SettingsOutcome::None
            }
            kind => {
                if self.scroll.wheel(kind) {
                    self.drag();
                }
                SettingsOutcome::None
            }
        }
    }

    /// Selects the row with this label.
    pub fn choose(&mut self, label: &str) {
        let at = ROWS.iter().position(|r| r.1 == label);
        debug_assert!(at.is_some(), "no settings row {label:?}");
        self.selected = at.unwrap_or(0);
    }

    /// Every row as (section, label, value now, changed in Search's row): only the six config.json switches are.
    pub fn rows(&self) -> Vec<(&'static str, &'static str, String, bool)> {
        let mut section = "";
        ROWS.iter()
            .map(|(head, label, item)| {
                section = head.unwrap_or(section);
                let in_place = matches!(item, Item::Scrollbar | Item::RestoreScreens | Item::Preview | Item::Wrap | Item::NotifySound | Item::NotifyBell);
                (section, *label, self.value(*item), in_place)
            })
            .collect()
    }

    #[cfg(test)]
    pub fn chosen(&self) -> &'static str {
        ROWS[self.selected].1
    }

    #[cfg(test)]
    pub fn hook_row_value(&self) -> String {
        self.value(Item::Hook)
    }

    fn value(&self, item: Item) -> String {
        let c = &self.cfg;
        match item {
            Item::Scrollbar => on_off(c.scrollbar),
            Item::Clock => match c.clock {
                crate::config::Clock::Off => "off".into(),
                crate::config::Clock::Time => "time".into(),
                crate::config::Clock::Date => "date".into(),
            },
            Item::Battery => match c.battery {
                crate::config::Battery::Off => "off".into(),
                crate::config::Battery::Percent => "percent".into(),
                crate::config::Battery::Time => "time".into(),
            },
            Item::RestoreScreens => on_off(c.restore_screens),
            Item::Preview => on_off(c.preview),
            Item::Wrap => on_off(c.preview_wrap),
            Item::Theme => match c.theme {
                ThemeMode::Auto => "auto".into(),
                ThemeMode::Dark => "dark".into(),
                ThemeMode::Light => "light".into(),
            },
            Item::Paths => match c.paths {
                PathStyle::Home => "from home".into(),
                PathStyle::Full => "in full".into(),
            },
            Item::Images => match c.images {
                ImageMode::Auto => "auto".into(),
                ImageMode::Blocks => "blocks".into(),
                ImageMode::Off => "off".into(),
            },
            Item::Tmux => match c.tmux {
                TmuxOffer::Ask => "ask".into(),
                TmuxOffer::NewWindow => "new window".into(),
                TmuxOffer::Stay => "stay".into(),
            },
            Item::Prefix => c.prefix.label().into(),
            Item::NotifySound => on_off(c.notify.sound),
            Item::NotifyBell => on_off(c.notify.bell),
            Item::PaneBorder => match c.pane_border {
                BorderMode::Always => "always".into(),
                BorderMode::Multiple => "multiple".into(),
                BorderMode::Never => "never".into(),
            },
            Item::SidebarWidth => c.sidebar_width.to_string(),
            Item::TreeWidth => c.tree_width.to_string(),
            Item::ContentWidth => c.content_width.to_string(),
            Item::Order => if c.layout.files_first { ORDER_FILES_FIRST } else { ORDER_PANES_FIRST }.into(),
            Item::Editor => if c.editor.trim().is_empty() { EDITOR_AUTOMATIC.into() } else { c.editor.trim().into() },
            Item::Scrollback => c.scrollback.to_string(),
            Item::PaneGap => c.pane_gap.to_string(),
            Item::EditConfig => String::new(),
            Item::Hook if self.hook_installed && self.resume_changed && self.resume_unread => "confirmed resume lines unreadable, confirm".into(),
            Item::Hook if self.hook_installed && self.resume_changed => "a resume line changed, confirm".into(),
            Item::Hook => if self.hook_installed { "installed" } else { "not installed" }.into(),
            Item::Messaging => on_off(crate::policy::current().on),
            Item::PanesStop => if crate::policy::current().allow_from_panes { "yes" } else { "no" }.into(),
            Item::Topology | Item::Accounts | Item::Preset => String::new(),
            Item::ReleaseCheck => if crate::release::daily() == Some(true) { "daily" } else { "off" }.into(),
        }
    }

    fn apply(&mut self, delta: i32, cfg: &mut Config) -> SettingsOutcome {
        self.message = None;
        match ROWS[self.selected].2 {
            Item::Scrollbar => cfg.scrollbar = !cfg.scrollbar,
            Item::Clock => {
                use crate::config::Clock::{Date, Off, Time};
                const WAYS: [crate::config::Clock; 3] = [Off, Time, Date];
                let now = WAYS.iter().position(|w| *w == cfg.clock).unwrap_or(0) as i32;
                cfg.clock = WAYS[(now + delta).rem_euclid(3) as usize];
            }
            Item::Battery => {
                use crate::config::Battery::{Off, Percent, Time};
                const WAYS: [crate::config::Battery; 3] = [Off, Percent, Time];
                let now = WAYS.iter().position(|w| *w == cfg.battery).unwrap_or(0) as i32;
                cfg.battery = WAYS[(now + delta).rem_euclid(3) as usize];
            }
            Item::RestoreScreens => cfg.restore_screens = !cfg.restore_screens,
            Item::Preview => cfg.preview = !cfg.preview,
            Item::Wrap => cfg.preview_wrap = !cfg.preview_wrap,
            Item::Theme => {
                let i = THEMES.iter().position(|m| *m == cfg.theme).unwrap_or(0) as i32;
                cfg.theme = THEMES[(i + delta).rem_euclid(THEMES.len() as i32) as usize];
            }
            Item::Paths => cfg.paths = if cfg.paths == PathStyle::Home { PathStyle::Full } else { PathStyle::Home },
            Item::Images => {
                let i = IMAGES.iter().position(|m| *m == cfg.images).unwrap_or(0) as i32;
                cfg.images = IMAGES[(i + delta).rem_euclid(IMAGES.len() as i32) as usize];
            }
            Item::Tmux => {
                let i = TMUX.iter().position(|m| *m == cfg.tmux).unwrap_or(0) as i32;
                cfg.tmux = TMUX[(i + delta).rem_euclid(TMUX.len() as i32) as usize];
            }
            Item::Prefix => {
                let i = PREFIXES.iter().position(|m| *m == cfg.prefix).unwrap_or(0) as i32;
                cfg.prefix = PREFIXES[(i + delta).rem_euclid(PREFIXES.len() as i32) as usize];
            }
            Item::NotifySound => cfg.notify.sound = !cfg.notify.sound,
            Item::NotifyBell => cfg.notify.bell = !cfg.notify.bell,
            Item::PaneBorder => {
                let i = BORDERS.iter().position(|b| *b == cfg.pane_border).unwrap_or(0) as i32;
                cfg.pane_border = BORDERS[(i + delta).rem_euclid(BORDERS.len() as i32) as usize];
            }
            // Step of two cells: at one per step, crossing a width takes forever.
            Item::SidebarWidth => cfg.sidebar_width = bump(cfg.sidebar_width, delta * 2, SIDEBAR_WIDTH),
            Item::TreeWidth => cfg.tree_width = bump(cfg.tree_width, delta * 2, TREE_WIDTH),
            Item::ContentWidth => cfg.content_width = bump(cfg.content_width, delta * 2, CONTENT_WIDTH),
            Item::PaneGap => cfg.pane_gap = bump(cfg.pane_gap, delta, PANE_GAP),
            Item::Order => cfg.layout = if cfg.layout.files_first { crate::config::Order::default() } else { crate::config::Order::files_first() },
            Item::Editor => {
                let env = std::env::var("EDITOR").ok();
                let dirs: Vec<&std::path::Path> = EDITOR_DIRS.iter().map(std::path::Path::new).collect();
                self.open_list(editors_found(env.as_deref(), &dirs));
                return SettingsOutcome::None;
            }
            Item::Scrollback => cfg.scrollback = snap_history(cfg.scrollback, delta),
            Item::Hook => return self.toggle_hook(),
            Item::EditConfig => return SettingsOutcome::EditConfig,
            Item::Messaging => return SettingsOutcome::Mail(crate::app::MailAction::SetOn(!crate::policy::current().on)),
            Item::PanesStop => return SettingsOutcome::Mail(crate::app::MailAction::SetAllowFromPanes(!crate::policy::current().allow_from_panes)),
            Item::Topology => return SettingsOutcome::Topology,
            Item::Accounts => return SettingsOutcome::Accounts,
            Item::Preset => return SettingsOutcome::Preset,
            Item::ReleaseCheck => return SettingsOutcome::ReleaseCheck(crate::release::daily() != Some(true)),
        }
        self.cfg = cfg.clone();
        SettingsOutcome::Changed
    }

    /// Both ways ask first when a person has not yet read what changes; a changed resume line is confirmed before hooks can be removed here.
    fn toggle_hook(&mut self) -> SettingsOutcome {
        if self.inside {
            self.message = Some((true, crate::app::INSIDE_REFUSED.into()));
            return SettingsOutcome::None;
        }
        if self.hook_installed && self.resume_changed {
            return SettingsOutcome::InstallHook;
        }
        if self.hook_installed {
            return SettingsOutcome::RemoveHook;
        }
        if !crate::hook::first_installs().is_empty() {
            return SettingsOutcome::InstallHook;
        }
        match crate::hook::install() {
            Ok(done) if done.iter().any(|(_, r)| r.is_ok()) => self.hook_installed = true,
            Ok(done) => self.message = Some((true, done.iter().filter_map(|(_, r)| r.as_ref().err().cloned()).collect::<Vec<_>>().join("; "))),
            Err(e) => self.message = Some((true, format!("couldn't install the hook: {e}"))),
        }
        // The hook lives in ~/.claude, not in the config: nothing for the caller to save.
        SettingsOutcome::None
    }

    /// The list under the Editor row (a second press closes it): automatic, what was found, and the current word if it is neither.
    fn open_list(&mut self, found: Vec<String>) {
        if self.list.take().is_some() {
            return;
        }
        let now = self.cfg.editor.trim().to_string();
        let mut choices = vec![(EDITOR_AUTOMATIC.to_string(), String::new())];
        choices.extend(found.into_iter().map(|e| (e.clone(), e)));
        if !choices.iter().any(|c| c.1 == now) {
            choices.push((now.clone(), now.clone()));
        }
        let at = choices.iter().position(|c| c.1 == now).unwrap_or(0);
        self.list = Some(List { choices, at });
    }

    fn list_key(&mut self, code: crossterm::event::KeyCode, cfg: &mut Config) -> SettingsOutcome {
        use crossterm::event::KeyCode::*;
        let Some(l) = self.list.as_mut() else { return SettingsOutcome::None };
        let n = l.choices.len();
        match code {
            Up => l.at = (l.at + n - 1) % n,
            Down => l.at = (l.at + 1) % n,
            Enter | Char(' ') => {
                let at = l.at;
                return self.pick_editor(at, cfg);
            }
            Esc | Left | Right => self.list = None,
            _ => {}
        }
        SettingsOutcome::None
    }

    fn pick_editor(&mut self, j: usize, cfg: &mut Config) -> SettingsOutcome {
        let Some(l) = self.list.take() else { return SettingsOutcome::None };
        let Some((_, written)) = l.choices.get(j) else { return SettingsOutcome::None };
        if *written == cfg.editor.trim() {
            return SettingsOutcome::None;
        }
        cfg.editor = written.clone();
        self.cfg = cfg.clone();
        SettingsOutcome::Changed
    }

    /// A click on value `j` of the selected row; the arrows' way of getting there, from the value shown now.
    fn pick_value(&mut self, j: usize, cfg: &mut Config) -> SettingsOutcome {
        self.list = None;
        let Some(opts) = few(ROWS[self.selected].2) else { return SettingsOutcome::None };
        let now = opts.iter().position(|o| *o == self.value(ROWS[self.selected].2)).unwrap_or(0);
        if now == j {
            return SettingsOutcome::None;
        }
        self.apply(j as i32 - now as i32, cfg)
    }

    fn step(&mut self, delta: isize) {
        let n = ROWS.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
    }

    /// The selected row's line in `all`, or the list's highlighted one while it is open.
    fn line(&self, all: &[Line]) -> usize {
        let want = match &self.list {
            Some(l) => Line::Choice(l.at),
            None => Line::Row(self.selected),
        };
        all.iter().position(|l| *l == want).unwrap_or(0)
    }

    /// The heading over a row the keys select comes into view with it; the wheel leaves it.
    fn reveal(&self) {
        let all = self.lines();
        let at = self.line(&all);
        let head = (0..at).rev().take_while(|&i| !matches!(all[i], Line::Row(_))).last().unwrap_or(at);
        self.scroll.follow(head, self.scroll.page(), all.len());
    }

    /// A selected row the wheel moved out of view: the nearest row in view instead.
    fn drag(&mut self) {
        let all = self.lines();
        let at = self.line(&all);
        let to = self.scroll.within(at);
        let row = |l: &Line| if let Line::Row(i) = l { Some(*i) } else { None };
        let near = if to > at { all[to..].iter().find_map(row) } else { all[..=to].iter().rev().find_map(row) };
        if to != at && let Some(i) = near {
            self.selected = i;
        }
    }

}

fn on_off(v: bool) -> String {
    if v { "on" } else { "off" }.to_string()
}

/// Clamps rather than wraps - wrapping from 48 to 20 would look like a slider gone loose.
fn bump(v: u16, delta: i32, (lo, hi): (u16, u16)) -> u16 {
    (v as i32 + delta).clamp(lo as i32, hi as i32) as u16
}

/// The next round number: thousands up to ten thousand, ten thousands above, and the floor below the first thousand.
fn snap_history(v: usize, delta: i32) -> usize {
    let (lo, hi) = SCROLLBACK;
    let step = |v: usize| if v < 10_000 { 1_000 } else { 10_000 };
    let next = if delta > 0 {
        if v < 1_000 { 1_000 } else { (v / step(v) + 1) * step(v) }
    } else if v <= 1_000 {
        lo
    } else {
        // 10000 itself steps down by a thousand
        let s = step(v - 1);
        (v - 1) / s * s
    };
    next.clamp(lo, hi)
}

fn hint_strip(width: usize) -> Vec<String> {
    crate::chrome::hint(KEYS.iter().map(|k| (k.label, k.word)), width)
}

/// What the message line says under a selected row.
fn hint(item: Item) -> Option<&'static str> {
    match item {
        Item::Scrollback => Some(SCROLLBACK_HINT),
        Item::EditConfig => Some(CONFIG_HINT),
        _ => None,
    }
}

#[derive(PartialEq)]
enum Line {
    Head(&'static str),
    Sep,
    Row(usize),
    /// A line of the list open under its row.
    Choice(usize),
}

impl Settings {
    /// The list top to bottom: section headers, rows, the open list under its row, and a rule before the row that leaves the screen.
    fn lines(&self) -> Vec<Line> {
        let mut out = Vec::new();
        for (i, (header, _, item)) in ROWS.iter().enumerate() {
            if let Some(h) = header {
                out.push(Line::Head(h));
            }
            if *item == Item::EditConfig {
                out.push(Line::Sep);
            }
            out.push(Line::Row(i));
            if let Some(l) = self.list.as_ref().filter(|_| i == self.selected) {
                out.extend((0..l.choices.len()).map(Line::Choice));
            }
        }
        out
    }
}

/// The row drawn at a cell, by its index.
fn row_at(rows: &[(Rect, usize)], col: u16, row: u16) -> Option<usize> {
    rows.iter().find(|(rect, _)| rect.contains((col, row).into())).map(|(_, i)| *i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    fn theme() -> Theme {
        Theme::dark()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn search_changes_in_place_only_the_six_config_json_switches() {
        let cfg = Config::default();
        let in_place: Vec<&str> = Settings::new(&cfg).rows().into_iter().filter(|r| r.3).map(|r| r.1).collect();
        assert_eq!(in_place, ["Scrollbars", "File preview", "Wrap long lines", "Play a sound", "Ring the terminal bell", "Restore screens after a restart"]);
        for label in in_place {
            let mut s = Settings::new(&cfg);
            s.choose(label);
            let mut changed = cfg.clone();
            assert_eq!(s.key(key(KeyCode::Enter), &mut changed), SettingsOutcome::Changed, "{label}");
            let diff = |c: &Config| serde_json::to_value(c).unwrap();
            let (a, b) = (diff(&cfg), diff(&changed));
            let keys: Vec<&String> = a.as_object().unwrap().keys().filter(|k| a[k.as_str()] != b[k.as_str()]).collect();
            assert_eq!(keys.len(), 1, "{label}: one key changes: {keys:?}");
            assert!(b[keys[0].as_str()].is_boolean() || b[keys[0].as_str()].as_object().is_some(), "{label}: a switch");
        }
        assert_eq!(Settings::new(&cfg).rows().iter().find(|r| r.1 == "Wrap long lines").map(|r| r.0), Some("Files"), "the section a row is under");
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
    }

    fn at(item: Item, cfg: &Config) -> Settings {
        let mut s = Settings::new(cfg);
        s.selected = ROWS.iter().position(|r| r.2 == item).expect("item is in the table");
        s
    }

    #[test]
    fn enter_flips_a_toggle_in_the_config() {
        let mut cfg = Config::default();
        assert!(cfg.scrollbar);

        let mut s = at(Item::Scrollbar, &cfg);
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::Changed);
        assert!(!cfg.scrollbar);
        assert_eq!(s.value(Item::Scrollbar), "off", "the screen's copy updated along with the config");

        s.key(key(KeyCode::Char(' ')), &mut cfg);
        assert!(cfg.scrollbar);
    }

    #[test]
    fn every_notify_switch_has_its_own_field() {
        let mut cfg = Config::default();
        for (item, get) in [
            (Item::NotifySound, (|c: &Config| c.notify.sound) as fn(&Config) -> bool),
            (Item::NotifyBell, |c: &Config| c.notify.bell),
        ] {
            let before = get(&cfg);
            at(item, &cfg).key(key(KeyCode::Enter), &mut cfg);
            assert_ne!(get(&cfg), before, "{item:?}");
        }
    }

    #[test]
    fn widths_stop_at_the_bounds_without_wrapping() {
        let mut cfg = Config::default();
        let mut s = at(Item::SidebarWidth, &cfg);
        for _ in 0..40 {
            s.key(key(KeyCode::Right), &mut cfg);
        }
        assert_eq!(cfg.sidebar_width, 48);
        for _ in 0..40 {
            s.key(key(KeyCode::Left), &mut cfg);
        }
        assert_eq!(cfg.sidebar_width, 20);

        let mut s = at(Item::TreeWidth, &cfg);
        for _ in 0..60 {
            s.key(key(KeyCode::Left), &mut cfg);
        }
        assert_eq!(cfg.tree_width, 20);
        for _ in 0..60 {
            s.key(key(KeyCode::Right), &mut cfg);
        }
        assert_eq!(cfg.tree_width, 80);

        let mut s = at(Item::PaneGap, &cfg);
        for _ in 0..9 {
            s.key(key(KeyCode::Right), &mut cfg);
        }
        assert_eq!(cfg.pane_gap, 3);
        for _ in 0..9 {
            s.key(key(KeyCode::Left), &mut cfg);
        }
        assert_eq!(cfg.pane_gap, 0);
    }

    #[test]
    fn the_clock_cycles_off_time_date() {
        use crate::config::Clock::{Date, Off, Time};
        let mut cfg = Config::default();
        let mut s = at(Item::Clock, &cfg);
        assert_eq!(cfg.clock, Time);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.clock, Date);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.clock, Off);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.clock, Time, "the cycle closed");
    }

    #[test]
    fn the_battery_cycles_off_percent_time() {
        use crate::config::Battery::{Off, Percent, Time};
        let mut cfg = Config::default();
        let mut s = at(Item::Battery, &cfg);
        assert_eq!(cfg.battery, Percent);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.battery, Time);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.battery, Off);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.battery, Percent, "the cycle closed");
    }

    #[test]
    fn pane_border_cycles_through_every_mode_both_ways() {
        let mut cfg = Config::default();
        let mut s = at(Item::PaneBorder, &cfg);
        assert_eq!(cfg.pane_border, BorderMode::Always);

        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.pane_border, BorderMode::Multiple);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.pane_border, BorderMode::Never);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.pane_border, BorderMode::Always, "the cycle closed");

        s.key(key(KeyCode::Left), &mut cfg);
        assert_eq!(cfg.pane_border, BorderMode::Never, "left goes the other way");
    }

    #[test]
    fn paths_switch_between_from_home_and_in_full_and_are_saved_by_name() {
        let mut cfg = Config::default();
        let mut s = at(Item::Paths, &cfg);
        assert_eq!(s.value(Item::Paths), "from home");
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!((cfg.paths, s.value(Item::Paths).as_str()), (PathStyle::Full, "in full"));
        assert!(serde_json::to_string(&cfg).unwrap().contains(r#""paths":"full""#));
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.paths, PathStyle::Home);
    }

    #[test]
    fn preview_toggles_and_images_cycle_both_ways() {
        let mut cfg = Config::default();
        assert!(cfg.preview);
        let mut s = at(Item::Preview, &cfg);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert!(!cfg.preview);
        assert_eq!(s.value(Item::Preview), "off");

        let mut s = at(Item::Images, &cfg);
        assert_eq!(cfg.images, ImageMode::Auto);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.images, ImageMode::Blocks);
        assert_eq!(s.value(Item::Images), "blocks");
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.images, ImageMode::Off);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.images, ImageMode::Auto, "the cycle closed");
        s.key(key(KeyCode::Left), &mut cfg);
        assert_eq!(cfg.images, ImageMode::Off, "left goes the other way");

        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""images":"off""#), "{json}");
        let old: Config = serde_json::from_str("{}").unwrap();
        assert!(old.preview && old.images == ImageMode::Auto, "an old config gets the defaults");
    }

    #[test]
    fn the_tmux_offer_cycles_both_ways() {
        let mut cfg = Config::default();
        assert_eq!(cfg.tmux, TmuxOffer::Ask);
        let mut s = at(Item::Tmux, &cfg);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.tmux, TmuxOffer::NewWindow);
        assert_eq!(s.value(Item::Tmux), "new window");
        s.key(key(KeyCode::Left), &mut cfg);
        assert_eq!(cfg.tmux, TmuxOffer::Ask, "left goes the other way");

        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""tmux":"ask""#), "{json}");
        cfg.tmux = TmuxOffer::NewWindow;
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""tmux":"new_window""#), "{json}");
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.tmux, TmuxOffer::Ask, "an old config gets the default");
    }

    #[test]
    fn the_prefix_is_control_b_until_changed_and_cycles() {
        let mut cfg = Config::default();
        assert_eq!(cfg.prefix, Prefix::CtrlB);
        let mut s = at(Item::Prefix, &cfg);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(s.value(Item::Prefix), "⌃+A");
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.prefix, Prefix::Off);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.prefix, Prefix::CtrlB, "the cycle closed");

        cfg.prefix = Prefix::CtrlB;
        assert!(serde_json::to_string(&cfg).unwrap().contains(r#""prefix":"ctrl_b""#));
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.prefix, Prefix::CtrlB, "an old config gets the default");
    }

    #[test]
    fn arrows_move_among_the_rows_and_wrap() {
        let mut cfg = Config::default();
        let mut s = Settings::new(&cfg);
        assert_eq!(s.selected, 0);
        s.key(key(KeyCode::Down), &mut cfg);
        assert_eq!(s.selected, 1);
        s.key(key(KeyCode::Up), &mut cfg);
        assert_eq!(s.selected, 0);
        s.key(key(KeyCode::Up), &mut cfg);
        assert_eq!(s.selected, ROWS.len() - 1, "wraps at the top");
        s.key(key(KeyCode::Down), &mut cfg);
        assert_eq!(s.selected, 0, "wraps at the bottom");
    }

    #[test]
    fn esc_closes_the_screen() {
        let mut cfg = Config::default();
        let mut s = Settings::new(&cfg);
        assert_eq!(s.key(key(KeyCode::Esc), &mut cfg), SettingsOutcome::Close);
    }

    #[test]
    fn a_click_on_a_row_selects_and_toggles_it() {
        let mut cfg = Config::default();
        let screen = Rect::new(0, 0, 80, 40);
        let mut buf = Buffer::empty(screen);
        let mut s = Settings::new(&cfg);
        let rows = s.draw(&mut buf, screen, &theme());

        let (rect, i) = *rows.iter().find(|(_, i)| ROWS[*i].2 == Item::SidebarWidth).unwrap();
        let before = cfg.sidebar_width;
        let click = mouse(MouseEventKind::Down(MouseButton::Left), rect.x + 1, rect.y);
        assert_eq!(s.mouse(click, screen, &mut cfg, &rows), SettingsOutcome::Changed);
        assert_eq!(s.selected, i);
        assert_eq!(cfg.sidebar_width, before + 2);

        let back = mouse(MouseEventKind::Down(MouseButton::Right), rect.x + 1, rect.y);
        assert_eq!(s.mouse(back, screen, &mut cfg, &rows), SettingsOutcome::Changed);
        assert_eq!(cfg.sidebar_width, before, "a right click steps back");

        assert_eq!(
            s.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 0), screen, &mut cfg, &rows),
            SettingsOutcome::Close
        );
    }

    #[test]
    fn the_wheel_walks_the_selection() {
        let mut cfg = Config::default();
        let screen = Rect::new(0, 0, 60, 30);
        let mut s = Settings::new(&cfg);
        s.mouse(mouse(MouseEventKind::ScrollDown, 30, 15), screen, &mut cfg, &[]);
        assert_eq!(s.selected, 3);
        s.mouse(mouse(MouseEventKind::ScrollUp, 30, 15), screen, &mut cfg, &[]);
        assert_eq!(s.selected, 0);
    }

    #[test]
    fn the_theme_cycles_auto_dark_light() {
        let mut cfg = Config::default();
        let mut s = at(Item::Theme, &cfg);
        assert_eq!(cfg.theme, ThemeMode::Auto);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!((cfg.theme, s.value(Item::Theme).as_str()), (ThemeMode::Dark, "dark"));
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.theme, ThemeMode::Light);
        s.key(key(KeyCode::Left), &mut cfg);
        assert_eq!(cfg.theme, ThemeMode::Dark, "left goes back");
    }

    #[test]
    fn every_row_is_drawn_with_its_value() {
        let screen = Rect::new(0, 0, 80, 60);
        let mut buf = Buffer::empty(screen);
        let s = Settings::new(&Config::default());
        let rows = s.draw(&mut buf, screen, &theme());
        assert_eq!(rows.len(), ROWS.len(), "every row fit");

        let (rect, _) = rows[0];
        let line: String = (rect.x..rect.right()).map(|x| buf[(x, rect.y)].symbol()).collect();
        assert!(line.contains("Theme"), "{line:?}");
        assert!(line.trim_end().ends_with("auto · dark · light"), "{line:?}");
    }

    #[test]
    fn the_cursor_is_the_accent_bar_and_values_stay_muted() {
        let cfg = Config::default();
        let s = at(Item::Prefix, &cfg);
        let screen = Rect::new(0, 0, 80, 40);
        let mut buf = Buffer::empty(screen);
        let th = theme();
        let rows = s.draw(&mut buf, screen, &th);
        let (cur, _) = *rows.iter().find(|(_, i)| *i == s.selected).unwrap();
        assert!((cur.x..cur.right()).all(|x| buf[(x, cur.y)].bg == th.accent && buf[(x, cur.y)].fg == th.ground),
            "the whole row, its value included");
        let (other, _) = rows[0];
        assert_eq!(buf[(other.right() - 1, other.y)].fg, th.muted, "a value off the cursor is muted");
        assert_eq!(buf[(other.x + 2, other.y)].fg, th.text, "and its label plain text");
    }

    #[test]
    fn hints_fit_the_panel() {
        let inner = Settings::new(&Config::default()).rect(Rect::new(0, 0, 200, 60)).width - 2 * crate::chrome::DIALOG_FRAME.horizontal;
        for hint in [SCROLLBACK_HINT, CONFIG_HINT] {
            let w = hint.chars().count() as u16;
            assert!(w <= inner, "{hint:?} is {w} cells, and the panel holds {inner}; it would be cut mid-word");
        }
    }

    fn text_of(buf: &Buffer, rect: Rect) -> String {
        (rect.x..rect.right()).map(|x| buf[(x, rect.y)].symbol()).collect()
    }

    #[test]
    fn the_screen_reads_as_sentences_in_this_order() {
        // Messaging's rows read the policy, which tests that change it hold this for
        let _policy = crate::policy::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let screen = Rect::new(0, 0, 80, 60);
        let mut buf = Buffer::empty(screen);
        let mut cfg = Config::default();
        cfg.notify.bell = true;
        let s = Settings::new(&cfg);
        let rows = s.draw(&mut buf, screen, &theme());
        let text: Vec<String> = (0..screen.height).map(|y| text_of(&buf, Rect::new(0, y, 80, 1))).collect();
        assert!(text.iter().any(|l| l.contains("Settings")));
        let shown: Vec<(String, String)> = rows
            .iter()
            .map(|(r, _)| {
                let l = text_of(&buf, *r);
                let l = l.trim();
                let (label, value) = l.split_at(l.find("  ").unwrap_or(l.len()));
                (label.trim_start_matches('│').trim().to_string(), value.trim().trim_end_matches('│').trim().to_string())
            })
            .collect();
        let want = [
            ("Theme", "auto · dark · light"), ("Pane borders", "always · multiple · never"), ("Gap between panes", "1"), ("Scrollbars", "on"),
            ("Clock in the top row", "off · time · date"), ("Battery in the top row", "off · percent · time"),
            ("Sidebar width", "34"), ("File tree width", "34"), ("Content width", "60"), ("Order", "panes, files · files, panes"),
            ("File preview", "on"), ("Wrap long lines", "off"), ("Images", "auto · blocks · off"), ("Show paths", "from home · in full"), ("Editor", "automatic"),
            ("Play a sound", "on"), ("Ring the terminal bell", "on"),
            ("Inside tmux", "ask · new window · stay"), ("tmux-style prefix", "off · ⌃+B · ⌃+A"), ("Terminal preset…", ""), ("History lines per pane", "10000"), ("Restore screens after a restart", "on"),
            ("Messaging", "on"), ("Programs in panes may stop or update nerd", "no"), ("Set up a topology…", ""), ("Accounts…", ""),
            ("Check for new releases", "off"),
            ("Agent hooks", if s.hook_installed { "installed" } else { "not installed" }), ("Edit config.json…", ""),
        ];
        assert_eq!(shown.len(), want.len());
        for (got, want) in shown.iter().zip(want) {
            assert_eq!((got.0.as_str(), got.1.as_str()), want);
        }
        let heads: Vec<&str> = ["Look", "Layout", "Files", "When an agent needs you", "Terminal", "Messages", "Updates", "Agents"].into();
        let at: Vec<usize> = heads.iter().map(|h| text.iter().position(|l| l.trim_matches(|c| c == '│' || c == ' ') == *h).expect(h)).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{at:?}");
        assert!(text.iter().any(|l| l.contains("──────")), "a rule sits above Edit config.json");
    }

    #[test]
    fn every_value_cycles_through_the_values_it_shows() {
        let mut cfg = Config::default();
        let walk = |item, cfg: &mut Config| {
            let mut s = at(item, cfg);
            let mut seen = vec![s.value(item)];
            for _ in 0..3 {
                s.key(key(KeyCode::Right), cfg);
                seen.push(s.value(item));
            }
            seen
        };
        assert_eq!(walk(Item::Theme, &mut cfg), ["auto", "dark", "light", "auto"]);
        assert_eq!(walk(Item::PaneBorder, &mut cfg), ["always", "multiple", "never", "always"]);
        assert_eq!(walk(Item::PaneGap, &mut cfg), ["1", "2", "3", "3"]);
        assert_eq!(walk(Item::Images, &mut cfg), ["auto", "blocks", "off", "auto"]);
        assert_eq!(walk(Item::Tmux, &mut cfg), ["ask", "new window", "stay", "ask"]);
        assert_eq!(walk(Item::Prefix, &mut cfg), ["⌃+B", "⌃+A", "off", "⌃+B"]);
        assert_eq!(walk(Item::Paths, &mut cfg), ["from home", "in full", "from home", "in full"]);
    }

    #[test]
    fn content_width_and_history_have_their_own_ranges_and_steps() {
        let mut cfg = Config::default();
        let mut s = at(Item::ContentWidth, &cfg);
        for _ in 0..80 {
            s.key(key(KeyCode::Right), &mut cfg);
        }
        assert_eq!(cfg.content_width, 120);
        for _ in 0..80 {
            s.key(key(KeyCode::Left), &mut cfg);
        }
        assert_eq!(cfg.content_width, 30);

        let mut s = at(Item::Scrollback, &cfg);
        let mut walk = |delta: KeyCode, cfg: &mut Config, n| (0..n).map(|_| { s.key(key(delta), cfg); cfg.scrollback }).collect::<Vec<_>>();
        assert_eq!(walk(KeyCode::Right, &mut cfg, 3), [20_000, 30_000, 40_000]);
        assert_eq!(walk(KeyCode::Left, &mut cfg, 5), [30_000, 20_000, 10_000, 9_000, 8_000]);
        cfg.scrollback = 100;
        assert_eq!(walk(KeyCode::Left, &mut cfg, 1), [100], "the floor holds");
        assert_eq!(walk(KeyCode::Right, &mut cfg, 1), [1_000], "from the floor up goes to a thousand");
        assert_eq!(walk(KeyCode::Left, &mut cfg, 1), [100], "and a thousand down goes back to the floor");
        cfg.scrollback = 10_500;
        assert_eq!(walk(KeyCode::Left, &mut cfg, 1), [10_000], "a value from the file snaps to a round one");
        cfg.scrollback = 12_345;
        assert_eq!(walk(KeyCode::Right, &mut cfg, 1), [20_000]);
        cfg.scrollback = 2_500;
        assert_eq!(walk(KeyCode::Right, &mut cfg, 1), [3_000]);
        cfg.scrollback = 100_000;
        assert_eq!(walk(KeyCode::Right, &mut cfg, 1), [100_000], "the ceiling holds");
        assert_eq!(at(Item::Scrollback, &cfg).value(Item::Scrollback), "100000");
    }

    #[test]
    fn every_limit_is_one_number_for_settings_the_drag_and_the_file() {
        use crate::config::{PANE_GAP, CONTENT_WIDTH, SIDEBAR_WIDTH, TREE_WIDTH};
        assert_eq!((SIDEBAR_WIDTH, TREE_WIDTH, CONTENT_WIDTH, PANE_GAP), ((20, 48), (20, 80), (30, 120), (0, 3)));
        let mut cfg = Config::default();
        for (item, get, lo, hi) in [
            (Item::SidebarWidth, (|c: &Config| c.sidebar_width) as fn(&Config) -> u16, SIDEBAR_WIDTH.0, SIDEBAR_WIDTH.1),
            (Item::TreeWidth, |c| c.tree_width, TREE_WIDTH.0, TREE_WIDTH.1),
            (Item::ContentWidth, |c| c.content_width, CONTENT_WIDTH.0, CONTENT_WIDTH.1),
        ] {
            let mut s = at(item, &cfg);
            for _ in 0..100 {
                s.key(key(KeyCode::Left), &mut cfg);
            }
            assert_eq!(get(&cfg), lo, "{item:?}");
            for _ in 0..100 {
                s.key(key(KeyCode::Right), &mut cfg);
            }
            assert_eq!(get(&cfg), hi, "{item:?}");
        }
        let wild = Config { sidebar_width: 1, tree_width: 1, content_width: 500, scrollback: 5, ..Config::default() }.clamped();
        assert_eq!((wild.sidebar_width, wild.tree_width, wild.content_width, wild.scrollback), (20, 20, 120, 100));
    }

    #[test]
    fn the_message_line_explains_the_selected_row() {
        let screen = Rect::new(0, 0, 100, 40);
        let cfg = Config::default();
        for (item, want) in [(Item::Scrollback, SCROLLBACK_HINT), (Item::EditConfig, CONFIG_HINT)] {
            let mut buf = Buffer::empty(screen);
            let s = at(item, &cfg);
            s.draw(&mut buf, screen, &theme());
            let all: String = (0..screen.height).map(|y| text_of(&buf, Rect::new(0, y, 100, 1))).collect::<Vec<_>>().join("\n");
            assert!(all.contains(want), "{item:?}");
        }
    }

    #[test]
    fn a_hooked_agent_asks_to_be_unhooked_and_edit_config_leaves_the_screen() {
        let mut cfg = Config::default();
        let mut s = at(Item::Hook, &cfg);
        s.hook_installed = true;
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::RemoveHook);
        let mut s = at(Item::EditConfig, &cfg);
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::EditConfig);
    }

    #[test]
    fn a_refusal_wider_than_the_window_is_shown_whole_and_every_row_still_answers_its_click() {
        let screen = Rect::new(0, 0, 100, 60);
        let mut cfg = Config::default();
        let mut s = at(Item::Hook, &cfg);
        s.inside = true;
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::None);
        assert!(crate::app::INSIDE_REFUSED.chars().count() > crate::chrome::WINDOW_W as usize, "the case this test is for");
        let mut buf = Buffer::empty(screen);
        let rows = s.draw(&mut buf, screen, &theme());
        let text: Vec<String> = (0..screen.height).map(|y| text_of(&buf, Rect::new(0, y, screen.width, 1))).collect();
        let words = text.iter().map(|l| l.trim_matches(|c| c == '│' || c == ' ')).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        assert!(words.contains(crate::app::INSIDE_REFUSED), "{text:#?}");
        assert_eq!(rows.len(), ROWS.len(), "no row lost to the second line");
        for (r, i) in &rows {
            assert!(text_of(&buf, *r).contains(ROWS[*i].1), "row {i} is drawn where a click finds it");
        }
        let theme_row = rows.iter().find(|(_, i)| ROWS[*i].2 == Item::Theme).unwrap().0;
        let click = crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), column: theme_row.x + 2, row: theme_row.y, modifiers: crossterm::event::KeyModifiers::NONE };
        assert_eq!(s.mouse(click, screen, &mut cfg, &rows), SettingsOutcome::Changed);
        assert_eq!(cfg.theme, ThemeMode::Dark, "the click on Theme changed the theme");
    }

    #[test]
    fn a_message_never_takes_a_row_and_hovering_keeps_the_window_where_it_was_drawn() {
        let mut cfg = Config::default();
        let draw = |s: &Settings, screen: Rect| {
            let mut buf = Buffer::empty(screen);
            let rows = s.draw(&mut buf, screen, &theme());
            (buf, rows)
        };
        let narrow = Rect::new(0, 0, 40, 60);
        let mut s = at(Item::Theme, &cfg);
        let (_, rows) = draw(&s, narrow);
        let width = s.rect(narrow).width.saturating_sub(4) as usize;
        assert!(CONFIG_HINT.chars().count() > width, "a hint that wraps at 40 columns");
        let before = s.rect(narrow);
        let edit = rows.iter().find(|(_, i)| ROWS[*i].2 == Item::EditConfig).unwrap().0;
        let moved = crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Moved, column: edit.x + 2, row: edit.y, modifiers: crossterm::event::KeyModifiers::NONE };
        s.mouse(moved, narrow, &mut cfg, &rows);
        assert_eq!(s.chosen(), "Edit config.json…");
        assert_eq!(s.rect(narrow), before, "hovering a row with a long hint does not move the rows under the pointer");
        let (buf, again) = draw(&s, narrow);
        assert_eq!(again, rows);
        for (r, i) in &again {
            assert!(text_of(&buf, *r).contains(&ROWS[*i].1.chars().take(12).collect::<String>()), "row {i} is drawn where a click finds it");
        }

        let short = Rect::new(0, 0, 100, 12);
        let mut s = at(Item::Hook, &cfg);
        s.inside = true;
        s.key(key(KeyCode::Enter), &mut cfg);
        let (buf, rows) = draw(&s, short);
        let said_then = s.message.replace((true, "short".into()));
        let (_, plain) = draw(&s, short);
        s.message = said_then;
        assert!(!rows.is_empty() && rows == plain, "a long message takes the one row a short one does, never a row of the list: {rows:?} {plain:?}");
        let text: Vec<String> = (0..short.height).map(|y| text_of(&buf, Rect::new(0, y, short.width, 1))).collect();
        let said = text.iter().find(|l| l.contains("Not from a window")).expect("the message's start is shown");
        assert!(said.trim_matches(|c| c == '│' || c == ' ').ends_with('…'), "cut at its end: {said}");
        let first = rows[0];
        let click = crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), column: first.0.x + 2, row: first.0.y, modifiers: crossterm::event::KeyModifiers::NONE };
        s.mouse(click, short, &mut cfg, &rows);
        assert_eq!(s.chosen(), ROWS[first.1].1, "a click hits the row drawn there");
    }

    #[test]
    fn an_unreadable_record_is_called_that_on_the_hook_item_and_fits_beside_its_label() {
        let mut s = at(Item::Hook, &Config::default());
        (s.hook_installed, s.resume_changed, s.resume_unread) = (true, true, true);
        assert_eq!(s.hook_row_value(), "confirmed resume lines unreadable, confirm");
        let screen = Rect::new(0, 0, 120, 60);
        let mut buf = Buffer::empty(screen);
        let rows = s.draw(&mut buf, screen, &theme());
        let (row, _) = rows.iter().find(|(_, i)| ROWS[*i].2 == Item::Hook).unwrap();
        let line = text_of(&buf, *row);
        assert!(line.contains("Agent hooks ") && line.trim_end().ends_with("confirmed resume lines unreadable, confirm"), "{line:?}");
    }

    #[test]
    fn a_changed_resume_line_turns_the_hook_item_into_its_confirmation() {
        let mut cfg = Config::default();
        let mut s = at(Item::Hook, &cfg);
        (s.hook_installed, s.resume_changed) = (true, true);
        assert_eq!(s.hook_row_value(), "a resume line changed, confirm");
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::InstallHook, "the window that asks to confirm");
        s.resume_changed = false;
        assert_eq!(s.hook_row_value(), "installed");
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::RemoveHook, "confirmed: the ordinary item");
        (s.resume_changed, s.inside) = (true, true);
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::None);
        assert_eq!(s.message, Some((true, crate::app::INSIDE_REFUSED.into())), "not from a window inside a pane");
    }

    #[test]
    fn a_short_screen_scrolls_to_the_selected_row() {
        let screen = Rect::new(0, 0, 80, 14);
        let mut buf = Buffer::empty(screen);
        let s = at(Item::EditConfig, &Config::default());
        let rows = s.draw(&mut buf, screen, &theme());
        assert!(rows.iter().any(|(_, i)| *i == ROWS.len() - 1), "the last row is on screen");
    }

    #[test]
    fn tiny_screen_does_not_panic() {
        for (w, h) in [(1, 1), (3, 2), (10, 4), (46, 3)] {
            let screen = Rect::new(0, 0, w, h);
            let mut buf = Buffer::empty(screen);
            let mut s = Settings::new(&Config::default());
            s.message = Some((true, "an error wider than the window itself, so it gets truncated".to_string()));
            s.draw(&mut buf, screen, &theme());
        }
    }

    fn drawn(s: &Settings) -> (Buffer, Vec<(Rect, usize)>) {
        let screen = Rect::new(0, 0, 80, 70);
        let mut buf = Buffer::empty(screen);
        let rows = s.draw(&mut buf, screen, &theme());
        (buf, rows)
    }

    fn click(s: &mut Settings, cfg: &mut Config, rows: &[(Rect, usize)], at: Rect) -> SettingsOutcome {
        s.mouse(mouse(MouseEventKind::Down(MouseButton::Left), at.x, at.y), Rect::new(0, 0, 80, 70), cfg, rows)
    }

    fn changed_keys(a: &Config, b: &Config) -> Vec<String> {
        let (a, b) = (serde_json::to_value(a).unwrap(), serde_json::to_value(b).unwrap());
        a.as_object().unwrap().keys().filter(|k| a[k.as_str()] != b[k.as_str()]).cloned().collect()
    }

    #[test]
    fn a_row_with_a_few_values_shows_them_all_with_the_current_one_bold() {
        use ratatui::style::Modifier;
        let mut cfg = Config::default();
        let s = Settings::new(&cfg);
        let (buf, rows) = drawn(&s);
        for item in [Item::Theme, Item::PaneBorder, Item::Clock, Item::Battery, Item::Paths, Item::Images, Item::Tmux, Item::Prefix, Item::Order] {
            let opts = few(item).unwrap();
            let (row, i) = *rows.iter().find(|(_, i)| ROWS[*i].2 == item).unwrap();
            assert!(text_of(&buf, row).trim_end().ends_with(&opts.join(" · ")), "{item:?}");
            let now = opts.iter().position(|o| *o == s.value(ROWS[i].2)).unwrap();
            let mut cells: Vec<Rect> = s.hits.borrow().iter().filter(|(_, h)| matches!(h, Hit::Value(r, _) if *r == i)).map(|(r, _)| *r).collect();
            cells.sort_by_key(|r| r.x);
            assert_eq!(cells.len(), opts.len(), "{item:?}: a click target per value");
            for (j, rect) in cells.iter().enumerate() {
                let bold = buf[(rect.x, rect.y)].modifier.contains(Modifier::BOLD);
                assert_eq!(bold, j == now, "{item:?} value {j}");
            }
        }
        cfg.theme = ThemeMode::Dark;
        let (buf, rows) = drawn(&Settings::new(&cfg));
        let row = rows[0].0;
        let line = text_of(&buf, row);
        assert!(buf[(row.x + line.find("dark").unwrap() as u16, row.y)].modifier.contains(Modifier::BOLD), "the current one moves with the setting");
        assert!(!buf[(row.x + line.find("auto").unwrap() as u16, row.y)].modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_click_on_a_value_writes_that_row_s_key_and_nothing_else() {
        let want = [
            (Item::Theme, "theme"), (Item::PaneBorder, "pane_border"), (Item::Clock, "clock"), (Item::Battery, "battery"),
            (Item::Paths, "paths"), (Item::Images, "images"), (Item::Tmux, "tmux"), (Item::Prefix, "prefix"), (Item::Order, "layout"),
        ];
        for (item, key) in want {
            let before = Config::default();
            let n = few(item).unwrap().len();
            for j in 0..n {
                let mut cfg = before.clone();
                let mut s = Settings::new(&cfg);
                let (_, rows) = drawn(&s);
                let mut cells: Vec<Rect> = s.hits.borrow().iter().filter(|(_, h)| matches!(h, Hit::Value(r, _) if ROWS[*r].2 == item)).map(|(r, _)| *r).collect();
                cells.sort_by_key(|r| r.x);
                let now = few(item).unwrap().iter().position(|o| *o == s.value(item)).unwrap();
                let out = click(&mut s, &mut cfg, &rows, cells[j]);
                if j == now {
                    assert_eq!((out, changed_keys(&before, &cfg)), (SettingsOutcome::None, vec![]), "{item:?}: the current value is a no-op");
                } else {
                    assert_eq!((out, changed_keys(&before, &cfg)), (SettingsOutcome::Changed, vec![key.to_string()]), "{item:?} value {j}");
                    assert_eq!(s.value(item), few(item).unwrap()[j], "{item:?}: the row shows what was clicked");
                }
            }
        }
        let cfg = Config::default();
        let s = Settings::new(&cfg);
        drawn(&s);
        assert!(s.hits.borrow().iter().all(|(_, h)| !matches!(h, Hit::Value(r, _) if ROWS[*r].2 == Item::ContentWidth)), "a number row stays a number row");
    }

    #[test]
    fn the_order_row_writes_the_layout_key_in_both_directions() {
        let mut cfg = Config::default();
        let mut s = at(Item::Order, &cfg);
        s.key(key(KeyCode::Enter), &mut cfg);
        assert_eq!(serde_json::to_value(&cfg).unwrap()["layout"], serde_json::json!(["files", "work"]));
        s.key(key(KeyCode::Left), &mut cfg);
        assert_eq!(serde_json::to_value(&cfg).unwrap()["layout"], serde_json::json!(["work", "files"]));
    }

    #[test]
    fn the_editor_row_opens_a_list_under_it_with_a_dot_on_the_current_one() {
        let mut cfg = Config { editor: "nvim".into(), ..Config::default() };
        let mut s = at(Item::Editor, &cfg);
        let before = s.lines().len();
        s.open_list(vec!["nvim".into(), "vim".into()]);
        assert_eq!(s.lines().len(), before + 3, "automatic, nvim, vim");
        let (buf, rows) = drawn(&s);
        let row = rows.iter().find(|(r, i)| ROWS[*i].2 == Item::Editor && !text_of(&buf, *r).contains("●")).unwrap().0;
        let under: Vec<String> = (1..=3).map(|d| text_of(&buf, Rect::new(row.x, row.y + d, row.width, 1))).collect();
        let marks: Vec<bool> = under.iter().map(|l| l.contains('●')).collect();
        assert_eq!(marks, [false, true, false], "{under:?}");
        assert!(under[1].contains("nvim") && under[2].contains("vim") && under[0].contains(EDITOR_AUTOMATIC));
        // a click on a list row writes `editor` alone and closes the list
        let before = cfg.clone();
        assert_eq!(click(&mut s, &mut cfg, &rows, Rect::new(row.x + 6, row.y + 3, 1, 1)), SettingsOutcome::Changed);
        assert_eq!((cfg.editor.as_str(), changed_keys(&before, &cfg), s.list.is_none()), ("vim", vec!["editor".to_string()], true));
        assert_eq!(s.value(Item::Editor), "vim");
        // the same choice again changes nothing
        s.open_list(vec!["nvim".into(), "vim".into()]);
        let (_, rows) = drawn(&s);
        assert_eq!(click(&mut s, &mut cfg, &rows, Rect::new(row.x + 6, row.y + 3, 1, 1)), SettingsOutcome::None);
    }

    #[test]
    fn the_list_answers_the_keys_and_a_click_off_it_closes_it() {
        let mut cfg = Config::default();
        let mut s = at(Item::Editor, &cfg);
        s.open_list(vec!["nvim".into(), "vim".into()]);
        assert_eq!(s.list.as_ref().unwrap().at, 0, "automatic is current while config.json names none");
        s.key(key(KeyCode::Down), &mut cfg);
        s.key(key(KeyCode::Down), &mut cfg);
        assert_eq!(s.key(key(KeyCode::Enter), &mut cfg), SettingsOutcome::Changed);
        assert_eq!(cfg.editor, "vim");
        s.open_list(vec!["nvim".into(), "vim".into()]);
        assert_eq!(s.key(key(KeyCode::Esc), &mut cfg), SettingsOutcome::None, "Esc closes the list, not the window");
        assert!(s.list.is_none());
        assert_eq!(s.key(key(KeyCode::Esc), &mut cfg), SettingsOutcome::Close);
        let before = cfg.clone();
        for what in ["label", "value", "close", "outside"] {
            s.open_list(vec!["nvim".into()]);
            let (_, rows) = drawn(&s);
            let theme = rows.iter().find(|(_, i)| ROWS[*i].2 == Item::Theme).unwrap().0;
            let dark = s.hits.borrow().iter().find(|(_, h)| matches!(h, Hit::Value(r, 1) if ROWS[*r].2 == Item::Theme)).unwrap().0;
            let spot = match what {
                "label" => Rect::new(theme.x + 3, theme.y, 1, 1),
                "value" => dark,
                "close" => crate::chrome::close_rect(s.rect(Rect::new(0, 0, 80, 70))),
                _ => Rect::new(0, 0, 1, 1),
            };
            assert_eq!(click(&mut s, &mut cfg, &rows, spot), SettingsOutcome::None, "{what}: nothing to save, the window stays");
            assert!(s.list.is_none(), "{what}: the click closed the list");
            assert!(changed_keys(&before, &cfg).is_empty(), "{what}: the clicked row kept its value, config.json is not written");
            assert_eq!(ROWS[s.selected].2, Item::Editor, "{what}: the selection stayed on Editor");
        }
    }

    #[test]
    fn the_wheel_walks_the_open_list_and_leaves_the_window_as_it_was() {
        let mut cfg = Config::default();
        let mut s = at(Item::Editor, &cfg);
        s.open_list(vec!["nvim".into(), "vim".into()]);
        let (_, rows) = drawn(&s);
        let wheel = |s: &mut Settings, cfg: &mut Config, kind| s.mouse(mouse(kind, 1, 1), Rect::new(0, 0, 80, 70), cfg, &rows);
        assert_eq!(wheel(&mut s, &mut cfg, MouseEventKind::ScrollDown), SettingsOutcome::None);
        assert_eq!(s.list.as_ref().map(|l| l.at), Some(1), "down a line, the list still open");
        wheel(&mut s, &mut cfg, MouseEventKind::ScrollDown);
        wheel(&mut s, &mut cfg, MouseEventKind::ScrollUp);
        assert_eq!(s.list.as_ref().map(|l| l.at), Some(1));
        assert_eq!((ROWS[s.selected].2, cfg.editor.as_str()), (Item::Editor, ""), "the selection stays and nothing is chosen");
    }

    #[test]
    fn an_editor_not_in_the_list_still_shows_and_is_marked() {
        let cfg = Config { editor: "hx".into(), ..Config::default() };
        let mut s = at(Item::Editor, &cfg);
        assert_eq!(s.value(Item::Editor), "hx");
        s.open_list(vec!["nvim".into()]);
        let l = s.list.as_ref().unwrap();
        assert_eq!(l.choices.last().unwrap().1, "hx");
        assert_eq!(l.at, l.choices.len() - 1);
        let (buf, rows) = drawn(&s);
        let row = rows.iter().find(|(_, i)| ROWS[*i].2 == Item::Editor).unwrap().0;
        assert!(text_of(&buf, Rect::new(row.x, row.y + 3, row.width, 1)).contains("● hx"));
    }

    #[test]
    fn the_editors_found_come_from_the_folders_and_a_path_in_editor() {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::paths::test_dir("editors");
        let make = |dir: &str, name: &str, mode: u32| {
            let d = root.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            let f = d.join(name);
            std::fs::write(&f, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            f
        };
        make("a", "vim", 0o755);
        make("a", "vi", 0o755);
        make("a", "nano", 0o755);
        make("b", "nvim", 0o644);
        make("c", "nvim", 0o755);
        let custom = make("mine", "nvim", 0o755);
        let found = |env: Option<&str>, names: &[&str]| {
            let d: Vec<std::path::PathBuf> = names.iter().map(|n| root.join(n)).collect();
            editors_found(env, &d.iter().map(|p| p.as_path()).collect::<Vec<_>>())
        };
        assert_eq!(found(None, &["a", "b"]), ["vim"], "nvim that cannot run is not offered, and vi and nano never are");
        assert_eq!(found(None, &["a", "b", "c"]), ["nvim", "vim"]);
        assert_eq!(found(Some("nano"), &["a"]), ["vim"]);
        let word = custom.to_string_lossy().to_string();
        assert_eq!(found(Some(&format!("{word} -u x")), &["a"]), [word.clone(), "vim".to_string()], "a path in EDITOR outside the folders is offered as written");
        assert_eq!(found(Some(&word), &["a", "mine"]), ["nvim", "vim"], "one in a folder already searched is the bare name");
        assert_eq!(found(None, &[]), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn every_new_click_target_is_inside_a_row_the_hand_covers() {
        let cfg = Config { editor: "vim".into(), ..Config::default() };
        let mut s = at(Item::Editor, &cfg);
        s.open_list(vec!["nvim".into(), "vim".into()]);
        let (_, rows) = drawn(&s);
        let covered = |rect: &Rect| rows.iter().any(|(r, _)| r.contains((rect.x, rect.y).into()) && r.right() >= rect.right());
        assert_eq!(s.hits.borrow().iter().filter(|(_, h)| matches!(h, Hit::Choice(_))).count(), 3, "a target per list row");
        assert!(s.hits.borrow().iter().all(|(r, _)| covered(r)), "list rows");
        s.list = None;
        let (_, rows) = drawn(&s);
        let n = s.hits.borrow().len();
        assert!(n >= 9 * 2, "the values of every few-value row: {n}");
        assert!(s.hits.borrow().iter().all(|(r, _)| rows.iter().any(|(row, _)| row.contains((r.x, r.y).into()) && row.right() >= r.right())), "values");
    }
}
