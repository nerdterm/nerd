//! Delivery: queued messages into idle agents' panes, each by its agent's way in.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use serde_json::json;

use super::App;
use crate::agents::{MailForm, MailVia};
use crate::layout::PaneId;
use crate::mail::{Hold, Message, NOT_SUBMITTED, State, Via, WAITING_FOR_INBOX, WAITING_FOR_PROMPT};
use crate::policy::{self, Action, Mode};
use crate::term::AgentState;

/// An idle pane whose hook or extension has not taken its file by then gets the message typed.
const TAKE_BACK: Duration = Duration::from_secs(3);
const CLAIM_LOST: Duration = Duration::from_secs(60);
const INBOX_TIMEOUT: Duration = Duration::from_secs(5);
/// Some TUIs do not submit a paste and Enter that arrive in one write.
const CR_AFTER: Duration = Duration::from_millis(150);
const SUBMIT_CHECK: Duration = Duration::from_secs(2);
const OWNER_QUIET: Duration = Duration::from_secs(10);
/// A typed message whose Enter is held this long while its agent sits idle in front stays in the input, not sent.
const HOLD_MAX: Duration = Duration::from_secs(30);
/// A pane whose hand-over failed is not tried again on every tick.
const RETRY: Duration = Duration::from_secs(5);
const CURRENT_FOR: Duration = Duration::from_secs(2);
/// The step note of a message about to be pasted: a restart finds it pasted and not submitted.
const TYPING: &str = "typing hand-over";
/// How much of a typed message's last line, blanks left out, must end at the cursor for the input to count as kept.
const TAIL: usize = 12;

/// `socket_fdinfo` (sys/proc_info.h): `psi.soi_kind`, and `psi.soi_proto.pri_un.unsi_addr.ua_sun.sun_path`
/// (`struct un_sockinfo`: two u64 handles, then a `sockaddr_un`, whose path follows its length and family bytes).
const SOI_KIND: usize = 256;
const UN_PATH: usize = 282;
const SUN_PATH_LEN: usize = 104;
const SOCKINFO_UN: i32 = 3;
const PROC_PIDFDSOCKETINFO: i32 = 3;

enum Way {
    Inbox(Receiver<std::io::Result<()>>),
    Hook,
    Extension,
    /// true once the carriage return went in.
    Typed(bool),
}

struct Hand {
    id: String,
    way: Way,
    at: Instant,
    idle: Option<Instant>,
    claimed: Option<Instant>,
    /// Typed: a question showed or the idle prompt left after the paste, and whether the owner typed into the pane since.
    asked: bool,
    typed_over: bool,
    /// Typed: the prompt's row before the paste, and how many rows the text can take.
    prompt: (u16, u16),
    /// Typed: the end of the text's last line, blanks left out, and whether the cursor was hidden before the paste.
    tail: String,
    hidden: bool,
}

#[derive(Default)]
pub(crate) struct Delivery {
    started: bool,
    /// At most one hand-over in flight per pane.
    hands: HashMap<PaneId, Hand>,
    no_inbox: HashSet<PaneId>,
    failed_at: HashMap<PaneId, Instant>,
    /// Taken back from a hook or an extension: typed next.
    type_next: HashSet<String>,
    current: HashMap<String, (bool, Instant)>,
    warned_inbox: HashSet<PaneId>,
    warned_typed: HashSet<PaneId>,
}

impl App {
    pub(super) fn tick_deliver(&mut self) -> bool {
        let mut changed = false;
        if !self.mail.delivery.started {
            self.mail.delivery.started = true;
            changed = self.after_restart();
        }
        let mut done = HashSet::new();
        for pane in self.mail.delivery.hands.keys().copied().collect::<Vec<_>>() {
            let Some(hand) = self.mail.delivery.hands.remove(&pane) else { continue };
            let id = hand.id.clone();
            let before = self.mail.get(&id).map(|m| m.events.len());
            match self.poll(pane, hand) {
                Some(hand) => {
                    self.mail.delivery.hands.insert(pane, hand);
                }
                None => {
                    done.insert(pane);
                }
            }
            changed |= self.mail.get(&id).map(|m| m.events.len()) != before;
        }
        if !self.mail.msgs.iter().any(|m| m.state == State::Queued) {
            return changed;
        }
        let now = crate::hook::now();
        let mut pairs = HashSet::new();
        let queued: Vec<Message> = self.mail.msgs.iter().filter(|m| m.state == State::Queued).cloned().collect();
        for m in queued {
            if !pairs.insert((m.from.name().to_string(), m.to.name().to_string())) {
                continue;
            }
            let Some(pane) = m.to.pane() else { continue };
            let d = &self.mail.delivery;
            if done.contains(&pane) || d.hands.contains_key(&pane) || d.failed_at.get(&pane).is_some_and(|t| t.elapsed() < RETRY) {
                continue;
            }
            let Some(p) = self.pane(pane) else { continue };
            let (Some(agent), state) = (p.agent.clone(), p.term.state()) else { continue };
            if state == AgentState::Blocked {
                continue;
            }
            if self.stopped(&m, now) {
                changed = true;
                continue;
            }
            changed |= self.hand_over(pane, &agent, state, &m);
        }
        changed
    }

    /// The delivery re-check (F11): true when the policy as it is now holds or refuses `m`, which then has that state.
    pub(super) fn stopped(&mut self, m: &Message, now: u64) -> bool {
        let policy = policy::current();
        if !policy.on {
            return self.mail.set(&m.id, State::Held(Hold::Off), None, None);
        }
        let v = self.verdict_for(m, now);
        let stop = match v.action {
            Action::Allow => return false,
            Action::No if v.route.is_none() && policy.mode == Mode::Strict => State::Held(Hold::Mode),
            Action::No => State::Refused(v.why.clone()),
            Action::Ask if v.route.is_some() => State::Held(Hold::Route),
            Action::Ask => State::Held(Hold::CrossUid),
        };
        self.mail.set(&m.id, stop, None, Some(v.why))
    }

    /// A hand-over the previous run did not finish is made again, once: its frame's id makes a repeat recognisable.
    /// A message already pasted stays in the agent's input, not submitted.
    fn after_restart(&mut self) -> bool {
        let unfinished: Vec<(String, bool)> = self
            .mail
            .msgs
            .iter()
            .filter(|m| m.state == State::Delivered && m.via.is_none())
            .map(|m| (m.id.clone(), m.events.last().is_some_and(|s| s.note.as_deref() == Some(TYPING))))
            .collect();
        for (id, pasted) in &unfinished {
            if *pasted {
                self.mail.set(id, State::Delivered, Some(Via::Typed), Some(NOT_SUBMITTED.into()));
            } else {
                self.mail.set(id, State::Queued, None, Some("after a restart".into()));
            }
        }
        for e in std::fs::read_dir(crate::hook::state_dir()).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().ends_with(".mail") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
        !unfinished.is_empty()
    }

    /// Some: still in flight.
    fn poll(&mut self, pane: PaneId, mut h: Hand) -> Option<Hand> {
        let Some(state) = self.pane(pane).map(|p| p.term.state()) else {
            for ext in ["out", "json"] {
                crate::mail::mailbox_void(pane, &h.id, ext);
            }
            self.requeue(&h.id, "the pane closed");
            return None;
        };
        match h.way {
            Way::Inbox(ref rx) => {
                let r = match rx.try_recv() {
                    Ok(r) => r,
                    Err(TryRecvError::Empty) if h.at.elapsed() < INBOX_TIMEOUT => return Some(h),
                    Err(TryRecvError::Empty) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "no answer within 5 s")),
                    Err(TryRecvError::Disconnected) => Err(std::io::Error::other("the hand-over stopped")),
                };
                match r {
                    Ok(()) => self.handed(&h.id, Via::Inbox, None),
                    Err(e) => {
                        self.mail.delivery.no_inbox.insert(pane);
                        self.requeue(&h.id, &format!("inbox: {e}"));
                    }
                }
                None
            }
            Way::Hook | Way::Extension => {
                let (via, ext, who) = if matches!(h.way, Way::Hook) { (Via::Hook, "out", "hook") } else { (Via::Extension, "json", "extension") };
                if crate::mail::mailbox_sent(pane).contains(&h.id) {
                    self.handed(&h.id, via, Some(format!("claimed by the {who}")));
                    return None;
                }
                if crate::mail::mailbox(pane).join(format!("{}.claim", h.id)).exists() {
                    if h.claimed.get_or_insert_with(Instant::now).elapsed() >= CLAIM_LOST && crate::mail::mailbox_void(pane, &h.id, "claim") {
                        self.requeue(&h.id, &format!("the {who} claimed it and did not finish"));
                        return None;
                    }
                    return Some(h);
                }
                // The agent left and its mailbox went with it: no one will claim the file, and `void` cannot take it back.
                let gone = |e: &str| !crate::mail::mailbox(pane).join(format!("{}.{e}", h.id)).exists();
                if gone(ext) && gone("claim") && gone("sent") {
                    self.requeue(&h.id, &format!("the {who}'s mailbox was cleared"));
                    return None;
                }
                h.idle = if matches!(state, AgentState::Idle | AgentState::Done) { h.idle.or(Some(Instant::now())) } else { None };
                if h.idle.is_some_and(|t| t.elapsed() >= TAKE_BACK) && crate::mail::mailbox_void(pane, &h.id, ext) {
                    self.requeue(&h.id, &format!("the {who} did not take it"));
                    self.mail.delivery.type_next.insert(h.id);
                    return None;
                }
                Some(h)
            }
            Way::Typed(false) => {
                if h.at.elapsed() < CR_AFTER {
                    return Some(h);
                }
                h.typed_over |= self.mail.owner_typed.get(&pane).is_some_and(|t| *t > h.at);
                // A question after the paste would take this carriage return as its answer: held while one shows or the prompt is gone.
                let question = state == AgentState::Blocked || self.pane(pane).is_some_and(|p| p.term.shows_question());
                let held = question || !self.kept_input(pane, &h);
                if held && !h.asked {
                    let what = if question { "a question came up" } else { "the agent's prompt left the screen" };
                    crate::log::warn(&format!("pane {pane}: {what} before a typed message was submitted"));
                }
                h.asked |= held;
                let idle = matches!(state, AgentState::Idle | AgentState::Done);
                // Whatever holds it, an idle agent's input is not kept from the next message for ever.
                let expired = held && idle && h.at.elapsed() >= HOLD_MAX;
                if expired {
                    crate::log::warn(&format!("pane {pane}: a typed message waited {} s for its prompt and was left in the input", HOLD_MAX.as_secs()));
                }
                let front = || self.pane(pane).is_some_and(|p| p.agent.as_deref().is_some_and(|a| p.pty.agent_in_front(a)));
                // An agent that left will not bring its prompt back.
                if held && !expired && front() {
                    return Some(h);
                }
                // Once it is gone, Enter only into the input as nerd left it; never typed again, or it would be there twice.
                if h.asked && (h.typed_over || !idle || expired || !front()) {
                    crate::log::warn(&format!("pane {pane}: a typed message was not submitted"));
                    self.handed(&h.id, Via::Typed, Some(NOT_SUBMITTED.into()));
                    return None;
                }
                self.submit_typed(pane);
                self.handed(&h.id, Via::Typed, None);
                Some(Hand { way: Way::Typed(true), at: Instant::now(), ..h })
            }
            Way::Typed(true) => {
                if h.at.elapsed() < SUBMIT_CHECK {
                    return Some(h);
                }
                let last = self.pane(pane).and_then(|p| p.term.screen().live_contents().lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string));
                if last.is_some_and(|l| l.contains(&h.id)) && self.mail.delivery.warned_typed.insert(pane) {
                    crate::log::warn(&format!("pane {pane}: a typed message was not submitted"));
                }
                None
            }
        }
    }

    fn submit_typed(&mut self, pane: PaneId) {
        if let Some(p) = self.pane_mut(pane) {
            p.pty.write(b"\r");
        }
    }

    /// Delivered by `via`; a message the agent read meanwhile (`nerd inbox`) keeps its state.
    fn handed(&mut self, id: &str, via: Via, note: Option<String>) {
        if self.mail.get(id).is_some_and(|m| m.state == State::Delivered) {
            self.mail.set(id, State::Delivered, Some(via), note);
        } else {
            self.mail.update(id, |m| m.via = Some(via));
        }
    }

    fn requeue(&mut self, id: &str, note: &str) {
        if self.mail.get(id).is_some_and(|m| m.state == State::Delivered) {
            self.mail.set(id, State::Queued, None, Some(note.into()));
            // The way it went is over: queued again, it counts as unread until the next hand-over.
            self.mail.update(id, |m| m.via = None);
        }
    }

    /// True: the record changed.
    fn hand_over(&mut self, pane: PaneId, agent: &str, state: AgentState, m: &Message) -> bool {
        let mail = crate::agents::get(agent).and_then(|a| a.agent.mail);
        let via = mail.as_ref().map(|x| x.via).filter(|_| !self.mail.delivery.type_next.contains(&m.id));
        let framed = crate::mail::framed(m);
        if via == Some(MailVia::Inbox)
            && let Some((path, root)) = self.own_inbox(pane)
        {
            self.mail.set(&m.id, State::Delivered, None, Some("inbox hand-over".into()));
            let line = format!("{}\n", json!({ "type": "user", "message": { "role": "user", "content": framed } }));
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(send_inbox(&path, line.as_bytes(), root)));
            self.start(pane, &m.id, Way::Inbox(rx));
            return true;
        }
        if via.is_some() && self.hook_current(agent) {
            let (way, ext, who, bytes) = if via == Some(MailVia::Extension) {
                (Way::Extension, "json", "extension", json!({ "id": m.id, "frame": crate::mail::frame_line(m.from.name(), &m.id), "text": crate::mail::body(m) }))
            } else {
                let line = match mail.and_then(|x| x.form).unwrap_or(MailForm::Block) {
                    MailForm::Block => json!({ "decision": "block", "reason": framed }),
                    MailForm::Deny => json!({ "decision": "deny", "reason": framed }),
                    MailForm::Followup => json!({ "followup_message": framed }),
                };
                (Way::Hook, "out", "hook", line)
            };
            self.mail.set(&m.id, State::Delivered, None, Some(format!("{who} hand-over")));
            match crate::mail::mailbox_put(pane, &m.id, ext, format!("{bytes}\n").as_bytes()) {
                Ok(()) => self.start(pane, &m.id, way),
                Err(e) => {
                    self.requeue(&m.id, &format!("{who}: {e}"));
                    self.mail.delivery.failed_at.insert(pane, Instant::now());
                }
            }
            return true;
        }
        if self.pane(pane).is_some_and(|p| p.term.shows_question()) {
            return false;
        }
        let Some(row) = self.idle_prompt(pane) else { return self.wait_for_prompt(pane, agent, m) };
        let owner = self.mail.owner_typed.get(&pane).is_some_and(|t| t.elapsed() < OWNER_QUIET);
        if !matches!(state, AgentState::Idle | AgentState::Done) || owner || !self.pane(pane).is_some_and(|p| p.pty.agent_in_front(agent)) {
            return false;
        }
        self.mail.set(&m.id, State::Delivered, None, Some(TYPING.into()));
        let one_line = if self.pane(pane).is_some_and(|p| p.term.screen().bracketed_paste()) { framed } else { one_line(&framed) };
        // The rows the text can take in the input, each line wrapped at the pane's width past a prompt of a few cells, and two to spare.
        let (rows, cols) = self.pane(pane).map_or((1, 1), |p| p.term.screen().size());
        let span = one_line.split('\n').map(|l| (unicode_width::UnicodeWidthStr::width(l) + 4) / cols.max(1) as usize + 1).sum::<usize>() + 2;
        let span = span.min(rows as usize) as u16;
        let last: Vec<char> = one_line.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default().chars().filter(|c| !c.is_whitespace()).collect();
        let tail: String = last[last.len().saturating_sub(TAIL)..].iter().collect();
        let hidden = self.pane(pane).is_some_and(|p| p.term.screen().hide_cursor());
        if !self.paste_into(pane, &one_line) {
            self.requeue(&m.id, "the pane closed");
            return true;
        }
        self.mail.delivery.type_next.remove(&m.id);
        self.start(pane, &m.id, Way::Typed(false));
        if let Some(h) = self.mail.delivery.hands.get_mut(&pane) {
            (h.prompt, h.tail, h.hidden) = ((row, span), tail, hidden);
        }
        true
    }

    /// How the pane's agent draws its idle prompt; none for an agent whose manifest names none.
    fn prompt_of(&self, pane: PaneId) -> Option<crate::agents::Agent> {
        let a = self.pane(pane)?.agent.as_deref().and_then(crate::agents::get)?.agent;
        (!a.idle_text.is_empty()).then_some(a)
    }

    /// The row of the pane's agent's idle prompt, shown with an empty input.
    fn idle_prompt(&self, pane: PaneId) -> Option<u16> {
        let a = self.prompt_of(pane)?;
        self.pane(pane)?.term.idle_prompt(&looks(&a))
    }

    /// The input a message was typed into is still there, whatever the message holds: the cursor shown or hidden as
    /// before the paste, and the prompt mark still read, or the message's own end at the cursor (an input too short
    /// for it scrolls the mark away; a dialog that replaced it does not end with the message).
    fn kept_input(&self, pane: PaneId, h: &Hand) -> bool {
        let (Some(a), Some(p)) = (self.prompt_of(pane), self.pane(pane)) else { return false };
        let (row, span) = h.prompt;
        p.term.screen().hide_cursor() == h.hidden && (p.term.kept_prompt(&looks(&a), row, span) || p.term.ends_at_cursor(&h.tail))
    }

    /// Every queued message of `m`'s pair stays until the prompt shows; each record and daemon.log say why, once.
    fn wait_for_prompt(&mut self, pane: PaneId, agent: &str, m: &Message) -> bool {
        let note = if crate::agents::get(agent).is_some_and(|a| !a.agent.idle_text.is_empty()) { WAITING_FOR_PROMPT } else { WAITING_FOR_INBOX };
        let pair: Vec<String> = self
            .mail
            .msgs
            .iter()
            .filter(|x| x.state == State::Queued && x.to.pane() == Some(pane) && x.from.name() == m.from.name() && x.waiting_note() != Some(note))
            .map(|x| x.id.clone())
            .collect();
        for id in &pair {
            self.mail.set(id, State::Queued, None, Some(note.into()));
        }
        !pair.is_empty()
    }

    fn start(&mut self, pane: PaneId, id: &str, way: Way) {
        self.mail.delivery.hands.insert(pane, Hand { id: id.to_string(), way, at: Instant::now(), idle: None, claimed: None, asked: false, typed_over: false, prompt: (0, 0), tail: String::new(), hidden: false });
    }

    fn hook_current(&mut self, agent: &str) -> bool {
        let cache = &mut self.mail.delivery.current;
        if let Some((yes, at)) = cache.get(agent)
            && at.elapsed() < CURRENT_FOR
        {
            return *yes;
        }
        let yes = crate::hook::hook_current(agent);
        cache.insert(agent.to_string(), (yes, Instant::now()));
        yes
    }

    /// The inbox the pane's session recorded, only when a process of that pane is listening on it.
    /// With the pane's process the listener must descend from. Only an unisolated pane: under a profile the pane
    /// cannot reach every socket, and nerd must not write into one for it.
    fn own_inbox(&mut self, pane: PaneId) -> Option<(String, i32)> {
        let p = self.pane(pane)?;
        if !p.isolation.is_open() || self.mail.delivery.no_inbox.contains(&pane) {
            return None;
        }
        let path = std::fs::read_to_string(crate::hook::state_dir().join(format!("{pane}.inbox"))).ok()?.trim_end_matches('\n').to_string();
        if let Some(root) = p.pty.child_pid.map(|pid| pid as i32).filter(|root| inbox_of(&path, *root)) {
            return Some((path, root));
        }
        if self.mail.delivery.warned_inbox.insert(pane) {
            crate::log::warn(&format!("pane {pane}: its recorded inbox is not its own; delivering by hook"));
        }
        None
    }
}

/// How the agent draws its prompt, from its manifest.
pub(super) fn looks(a: &crate::agents::Agent) -> crate::term::Prompt<'_> {
    crate::term::Prompt { idle: &a.idle_text, busy: &a.busy_text, placeholder: &a.placeholder_text, hides_cursor: a.hides_cursor, busy_at: a.busy_at }
}

/// Without bracketed paste every newline would submit a line of its own and a tab would press Tab: one line, no tabs.
fn one_line(framed: &str) -> String {
    framed.replace("\r\n", "\n").replace(['\n', '\r'], " ⏎ ").replace('\t', " ")
}

/// The path may have been swapped since it was checked: the end actually reached must belong to the pane too.
fn send_inbox(path: &str, line: &[u8], root: i32) -> std::io::Result<()> {
    use std::io::Write;
    let mut s = std::os::unix::net::UnixStream::connect(path)?;
    let peer = nix::sys::socket::getsockopt(&s, nix::sys::socket::sockopt::LocalPeerPid).map_err(std::io::Error::from)?;
    if peer != root && !crate::transport::descendants(root, 256).contains(&peer) {
        return Err(std::io::Error::other(format!("the socket now answers from process {peer}, not this pane's")));
    }
    s.set_write_timeout(Some(INBOX_TIMEOUT))?;
    s.write_all(line)
}

/// A socket of the owner's at `path`, bound by `root` or a process below it.
fn inbox_of(path: &str, root: i32) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let Ok(md) = std::fs::symlink_metadata(path) else { return false };
    md.uid() == policy::owner_uid() && md.file_type().is_socket() && std::iter::once(root).chain(crate::transport::descendants(root, 256)).any(|pid| binds(pid, path.as_bytes()))
}

/// `pid` holds a unix socket bound at `path`.
fn binds(pid: i32, path: &[u8]) -> bool {
    use nix::libc::{PROC_PIDLISTFDS, PROX_FDTYPE_SOCKET, proc_fdinfo, proc_pidfdinfo, proc_pidinfo};
    if pid <= 0 || path.is_empty() || path.len() >= SUN_PATH_LEN {
        return false;
    }
    let size = std::mem::size_of::<proc_fdinfo>();
    // SAFETY: a null buffer asks only for the size; then the buffer is as long as the size passed.
    let need = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return false;
    }
    let mut fds: Vec<proc_fdinfo> = (0..need as usize / size + 16).map(|_| proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }).collect();
    let n = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), (fds.len() * size) as i32) };
    fds.truncate(n.max(0) as usize / size);
    fds.iter().filter(|f| f.proc_fdtype == PROX_FDTYPE_SOCKET as u32).any(|f| {
        let mut buf = [0u64; 128];
        // SAFETY: as above.
        let n = unsafe { proc_pidfdinfo(pid, f.proc_fd, PROC_PIDFDSOCKETINFO, buf.as_mut_ptr().cast(), 1024) };
        // SAFETY: plain bytes of a buffer we own.
        let b: &[u8; 1024] = unsafe { &*buf.as_ptr().cast() };
        let kind = i32::from_ne_bytes(b[SOI_KIND..SOI_KIND + 4].try_into().unwrap());
        n as usize >= UN_PATH + SUN_PATH_LEN && kind == SOCKINFO_UN && b[UN_PATH..UN_PATH + SUN_PATH_LEN].split(|c| *c == 0).next() == Some(path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Layout, Space, Tab};
    use crate::config::Config;
    use crate::mail::{Party, Step};
    use std::path::Path;

    #[test]
    fn typed_without_paste_mode_is_one_line_without_tabs() {
        assert_eq!(one_line("[frame]\r\na\tb\nc"), "[frame] ⏎ a b ⏎ c");
    }

    /// A state folder, a HOME and a policy of their own; `f` gets pane 1 "planner" and pane 2 "reader" running
    /// `agent`, whose typed bytes land in the file it is given.
    fn with_app(tag: &str, agent: &str, state: AgentState, f: impl FnOnce(&mut App, &Path, &Path)) {
        with_front(tag, agent, agent, state, f);
    }

    /// As `with_app`, with the program in front of pane 2's terminal named `front`.
    fn with_front(tag: &str, agent: &str, front_name: &str, state: AgentState, f: impl FnOnce(&mut App, &Path, &Path)) {
        let _l = policy::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        policy::replace(policy::Policy::default());
        crate::session::tests::with_temp_state_dir(tag, || {
            let home = crate::paths::test_dir(&format!("deliver-{tag}"));
            let old = crate::paths::TEST_HOME.with(|h| h.replace(Some(home.clone())));
            let mut app = App::new(Config::default());
            let typed = home.join("typed");
            let (master, mut front) = terminal(&typed, front_name);
            let (mut pty, _output) = crate::pty::Pty::fake(2, master);
            // the shell is this test process; the program in front of it is a `sleep` named `front_name`
            pty.child_pid = Some(std::process::id());
            let mut reader = crate::app::snapshots::agent_pane(&app, 2, state, 0);
            (reader.pty, reader.label, reader.agent) = (pty, Some("reader".into()), Some(agent.into()));
            let mut planner = crate::app::snapshots::agent_pane(&app, 1, AgentState::Idle, 0);
            planner.label = Some("planner".into());
            let mut layout = Layout::new(1);
            layout.split(crate::layout::Dir::Horizontal, 2);
            let tab = Tab { name: None, layout, panes: HashMap::from([(1, planner), (2, reader)]), isolation_new: None };
            app.spaces.push(Space { name: Some("work".into()), cwd: "/".into(), tabs: vec![tab], active_tab: 0, isolation_new: None, files: Default::default() });
            app.next_id = 3;
            f(&mut app, &home, &typed);
            let _ = front.kill();
            let _ = front.wait();
            crate::paths::TEST_HOME.with(|h| h.replace(old));
            let _ = std::fs::remove_dir_all(&home);
        });
        policy::replace(policy::Policy::default());
    }

    /// A real terminal in raw mode, whose foreground is a `sleep` called `name` in a session of its own; what is
    /// typed into the master is copied to `typed`.
    fn terminal(typed: &Path, name: &str) -> (std::fs::File, std::process::Child) {
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut t = nix::sys::termios::tcgetattr(&pty.slave).unwrap();
        nix::sys::termios::cfmakeraw(&mut t);
        nix::sys::termios::tcsetattr(&pty.slave, nix::sys::termios::SetArg::TCSANOW, &t).unwrap();
        let slave = std::fs::File::from(pty.slave);
        let mut cmd = std::process::Command::new("/bin/sleep");
        cmd.arg0(name).arg("600").stdin(slave.try_clone().unwrap()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        // SAFETY: only async-signal-safe calls after the fork.
        unsafe {
            cmd.pre_exec(|| {
                if nix::libc::setsid() < 0 || nix::libc::ioctl(0, nix::libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let front = cmd.spawn().unwrap();
        let mut out = std::fs::File::create(typed).unwrap();
        std::thread::spawn(move || {
            let (mut slave, mut buf) = (slave, [0u8; 4096]);
            while let Ok(n @ 1..) = slave.read(&mut buf) {
                let _ = out.write_all(&buf[..n]);
            }
        });
        (std::fs::File::from(pty.master), front)
    }

    fn queue(app: &mut App) -> String {
        queue_text(app, "find X")
    }

    fn queue_text(app: &mut App, text: &str) -> String {
        let (id, uid, now) = (crate::mail::new_id(), policy::owner_uid(), crate::hook::now());
        app.mail.add(Message {
            thread: id.clone(),
            id: id.clone(),
            reply_to: None,
            from: Party::Pane { pane: Some(1), name: "planner".into(), agent: Some("claude".into()), uid },
            to: Party::Pane { pane: Some(2), name: "reader".into(), agent: None, uid },
            text: text.into(),
            hops: vec!["planner".into(), "reader".into()],
            auto: false,
            created: now,
            state: State::Queued,
            via: None,
            events: vec![Step { state: State::Queued, at: now, note: None }],
            passed: false,
        });
        id
    }

    fn rec(app: &App, id: &str) -> Message {
        app.mail.get(id).unwrap().clone()
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// The pane's writer runs on a thread of its own.
    fn read_until(path: &Path, done: impl Fn(&str) -> bool) -> String {
        for _ in 0..200 {
            if done(&read(path)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        read(path)
    }

    fn install_hook(home: &Path, dir: &str, agent: &str) {
        std::fs::create_dir_all(home.join(dir)).unwrap();
        crate::hook::install_all().unwrap();
        assert!(crate::hook::hook_current(agent), "{agent}'s hook is current");
    }

    fn notes(m: &Message) -> Vec<(State, Option<String>)> {
        m.events.iter().map(|s| (s.state.clone(), s.note.clone())).collect()
    }

    fn log() -> String {
        read(&crate::session::state_dir().join("daemon.log"))
    }

    /// Codex's input prompt at idle, the cursor in it.
    fn prompt(app: &mut App) {
        app.pane_mut(2).unwrap().term.feed("\u{203a} ".as_bytes());
    }

    #[test]
    fn typing_pastes_then_sends_cr_after_150_ms() {
        with_app("typing", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            let framed = crate::mail::framed(&rec(app, &id)).replace('\n', " \u{23ce} ");
            assert!(app.tick_deliver());
            assert_eq!(read_until(typed, |s| s.len() >= framed.len()), framed);
            assert_eq!((rec(app, &id).state, rec(app, &id).via), (State::Delivered, None));
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(read(typed), framed, "no carriage return before 150 ms");
            std::thread::sleep(Duration::from_millis(150));
            app.tick_deliver();
            assert_eq!(read_until(typed, |s| s.ends_with('\r')), format!("{framed}\r"), "the carriage return as a write of its own");
            assert_eq!(rec(app, &id).via, Some(Via::Typed));
        });
    }

    /// A hook that says idle while the agent's numbered question is on screen: Claude's prompt, as it draws it.
    fn ask(app: &mut App, text: &str) {
        let t = &mut app.pane_mut(2).unwrap().term;
        t.set_blocked_text(crate::agents::blocked_text(Some("claude")));
        t.feed(text.as_bytes());
    }

    #[test]
    fn nothing_is_typed_while_a_numbered_question_is_on_screen_whatever_the_hook_says() {
        with_app("question", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            ask(app, "Do you want to proceed?\r\n\u{276f} 1. Yes\r\n  2. No");
            assert!(!app.tick_deliver());
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued));
        });
        with_app("question-prose", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            ask(app, "Do you want me to continue?\r\n\u{203a} ");
            assert!(app.tick_deliver(), "prose without a numbered choice is not a question");
            assert!(read_until(typed, |s| s.contains(&id)).contains(&id));
        });
    }

    #[test]
    fn a_question_after_the_paste_holds_its_carriage_return_and_a_pasted_message_is_never_queued_again() {
        with_app("question-after", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            assert!(app.tick_deliver());
            let pasted = read_until(typed, |s| s.contains(&id));
            ask(app, "\r\nDo you want to proceed?\r\n\u{276f} 1. Yes\r\n  2. No");
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), pasted, "no carriage return into the question");
            assert_eq!(rec(app, &id).via, None, "not handed before its carriage return");
            // The question is answered and goes: the carriage return follows.
            app.pane_mut(2).unwrap().term.feed("\x1b[2J\x1b[H\u{203a} ".as_bytes());
            app.tick_deliver();
            assert!(read_until(typed, |s| s.ends_with('\r')).ends_with('\r'));
            assert_eq!(rec(app, &id).via, Some(Via::Typed));
        });
        with_app("question-stays", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            assert!(app.tick_deliver());
            let pasted = read_until(typed, |s| s.contains(&id));
            ask(app, "\r\nDo you want to proceed?\r\n\u{276f} 1. Yes\r\n  2. No");
            app.mail.delivery.hands.get_mut(&2).unwrap().at = Instant::now().checked_sub(TAKE_BACK + Duration::from_millis(1)).unwrap();
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), pasted, "never a carriage return into the question");
            let m = rec(app, &id);
            assert_eq!((m.state.clone(), m.via), (State::Delivered, None), "held while the question shows, never queued again");
            assert!(log().contains("pane 2: a question came up before a typed message was submitted"), "{}", log());
            assert!(app.mail.delivery.hands.contains_key(&2), "still held");
            // The owner answers it in the pane; the question goes.
            app.mail.owner_typed.insert(2, Instant::now());
            app.tick_deliver();
            app.pane_mut(2).unwrap().term.feed("\x1b[2J\x1b[H\u{203a} ".as_bytes());
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), pasted, "no carriage return after the owner typed");
            let m = rec(app, &id);
            assert_eq!((m.state.clone(), m.via), (State::Delivered, Some(Via::Typed)));
            assert_eq!(notes(&m).last().and_then(|n| n.1.clone()).as_deref(), Some("typed, not submitted"));
            assert!(log().contains("pane 2: a typed message was not submitted"), "{}", log());
            assert!(!app.mail.delivery.hands.contains_key(&2), "the hand is over");
        });
        for case in ["not idle", "the shell in front"] {
            with_app(&format!("question-{}", case.replace(' ', "-")), "codex", AgentState::Idle, |app, _, typed| {
                let id = queue(app);
                prompt(app);
                assert!(app.tick_deliver());
                let pasted = read_until(typed, |s| s.contains(&id));
                ask(app, "\r\nDo you want to proceed?\r\n\u{276f} 1. Yes\r\n  2. No");
                std::thread::sleep(CR_AFTER + Duration::from_millis(20));
                app.tick_deliver();
                if case == "not idle" {
                    app.pane_mut(2).unwrap().term.set_hook_state(Some(AgentState::Working));
                } else {
                    let front = app.pane(2).unwrap().pty.foreground().unwrap();
                    app.pane_mut(2).unwrap().pty.child_pid = Some(front as u32);
                }
                app.pane_mut(2).unwrap().term.feed("\x1b[2J\x1b[H\u{203a} ".as_bytes());
                app.tick_deliver();
                std::thread::sleep(Duration::from_millis(60));
                assert_eq!(read(typed), pasted, "no carriage return: {case}");
                assert_eq!(notes(&rec(app, &id)).last().and_then(|n| n.1.clone()).as_deref(), Some("typed, not submitted"), "{case}");
            });
        }
    }

    /// Codex served by its shared daemon: no hook state, read by its own question text as it draws it.
    fn ask_codex(app: &mut App, text: &str) {
        let t = &mut app.pane_mut(2).unwrap().term;
        t.set_hook_state(None);
        t.set_blocked_text(crate::agents::blocked_text(Some("codex")));
        t.feed(text.as_bytes());
    }

    #[test]
    fn nothing_is_typed_into_a_codex_approval_when_no_hook_reports() {
        with_app("codex-approval", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            ask_codex(app, "Would you like to run the following command?\r\n\u{203a} 1. Yes, proceed (y)\r\n  2. Yes, and don't ask again (p)");
            assert!(!app.tick_deliver());
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued));
        });
    }

    #[test]
    fn nothing_is_typed_into_claudes_question_view_when_no_hook_reports() {
        for on in 0..3 {
            with_app(&format!("claude-question-{on}"), "claude", AgentState::Idle, |app, _, typed| {
                let id = queue(app);
                app.pane_mut(2).unwrap().term.set_hook_state(None);
                let list: Vec<String> = ["A", "B", "C"].iter().enumerate().map(|(i, o)| format!("{} {}. {o}\r\n     description of {o}", if i == on { "\u{276f}" } else { " " }, i + 1)).collect();
                ask(app, &format!("Which approach should I take?\r\n\r\n{}", list.join("\r\n")));
                assert!(!app.tick_deliver(), "the selection on {}", on + 1);
                std::thread::sleep(Duration::from_millis(60));
                assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued), "the selection on {}", on + 1);
            });
        }
    }

    #[test]
    fn a_codex_question_after_the_paste_holds_its_carriage_return_when_no_hook_reports() {
        let numbered = "\r\nWould you like to run the following command?\r\n  1. Yes, proceed (y)\r\n\u{203a} 2. Yes, and don't ask again";
        for (tag, question) in [("numbered", numbered), ("title", "\r\nWould you like to make the following edits?")] {
            with_app(&format!("codex-approval-after-{tag}"), "codex", AgentState::Idle, |app, _, typed| {
                let id = queue(app);
                ask_codex(app, "\u{203a} ");
                assert!(app.tick_deliver());
                let pasted = read_until(typed, |s| s.contains(&id));
                app.pane_mut(2).unwrap().term.feed(question.as_bytes());
                std::thread::sleep(CR_AFTER + Duration::from_millis(20));
                app.tick_deliver();
                std::thread::sleep(Duration::from_millis(60));
                assert_eq!(read(typed), pasted, "{tag}: no carriage return into the question");
                assert_eq!(rec(app, &id).via, None, "{tag}: not handed before its carriage return");
            });
        }
    }

    #[test]
    fn a_typed_message_left_in_the_input_is_found_on_the_live_screen_when_scrolled_back() {
        with_app("typed-left-scrolled", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            ask_codex(app, "\u{203a} ");
            assert!(app.tick_deliver());
            read_until(typed, |s| s.contains(&id));
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            assert!(read_until(typed, |s| s.ends_with('\r')).ends_with('\r'));
            let t = &mut app.pane_mut(2).unwrap().term;
            for i in 0..40 {
                t.feed(format!("line {i}\r\n").as_bytes());
            }
            t.feed(format!("\u{203a} [message from planner via nerd, id {id}]").as_bytes());
            t.scroll_by(-10);
            app.mail.delivery.hands.get_mut(&2).unwrap().at = Instant::now().checked_sub(SUBMIT_CHECK + Duration::from_millis(1)).unwrap();
            app.tick_deliver();
            assert!(log().contains("pane 2: a typed message was not submitted"), "{}", log());
        });
    }

    #[test]
    fn the_shell_in_front_is_never_typed_into() {
        with_app("shell-front", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            let front = app.pane(2).unwrap().pty.foreground().expect("the terminal has a foreground");
            // the agent left a moment ago: the probe still names it, and the shell has the terminal back
            app.pane_mut(2).unwrap().pty.child_pid = Some(front as u32);
            assert!(!app.tick_deliver());
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued));
            app.pane_mut(2).unwrap().pty.child_pid = Some(std::process::id());
            assert!(app.tick_deliver());
            assert!(read_until(typed, |s| s.contains(&id)).contains(&id), "typed once a program is in front again");
        });
    }

    #[test]
    fn a_program_other_than_the_agent_in_front_is_never_typed_into() {
        for front in ["less", "vim", "claude"] {
            with_front(&format!("other-front-{front}"), "codex", front, AgentState::Idle, |app, _, typed| {
                let id = queue(app);
                prompt(app);
                assert!(!app.tick_deliver(), "{front}");
                std::thread::sleep(Duration::from_millis(60));
                assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued), "{front}");
            });
        }
    }

    #[test]
    fn a_paste_while_a_window_is_open_goes_into_its_field_and_never_into_the_pane() {
        with_app("paste-window", "codex", AgentState::Idle, |app, _, typed| {
            app.spaces[0].tabs[0].layout.focus(2);
            app.overlay = app.run_action(crate::app::Action::SearchAll, &crate::app::MenuCtx::Global);
            app.paste("needle\x1b[201~ here\nrm -r ~/x\n");
            let crate::app::Overlay::Find(f) = &app.overlay else { panic!("Search stays") };
            assert_eq!(f.query, "needle[201~ here", "the first line, its controls dropped");
            app.overlay = app.run_action(crate::app::Action::RenamePane, &crate::app::MenuCtx::Pane(2));
            app.paste("boss\rignored");
            let crate::app::Overlay::Prompt(p, _) = &app.overlay else { panic!("the field stays") };
            assert!(p.value.ends_with("boss"), "{}", p.value);
            app.overlay = app.run_action(crate::app::Action::Settings, &crate::app::MenuCtx::Global);
            app.paste("dropped\n");
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), "", "nothing reached the pane");
            app.overlay = crate::app::Overlay::None;
            app.paste("ok");
            assert_eq!(read_until(typed, |s| s.contains("ok")), "ok", "with no window the pane gets it");
        });
    }

    #[test]
    fn a_message_goes_in_as_one_line_without_bracketed_paste() {
        for bracketed in [false, true] {
            with_app("one-line", "codex", AgentState::Idle, |app, _, typed| {
                if bracketed {
                    app.pane_mut(2).unwrap().term.feed(b"\x1b[?2004h");
                }
                let id = queue_text(app, "line one\nline two");
                prompt(app);
                let m = rec(app, &id);
                let want = if bracketed {
                    format!("\x1b[200~{}\x1b[201~", crate::mail::framed(&m))
                } else {
                    format!("{} \u{23ce} line one \u{23ce} line two", crate::mail::frame_line("planner", &id))
                };
                assert!(app.tick_deliver());
                assert_eq!(read_until(typed, |s| s.len() >= want.len()), want, "bracketed {bracketed}");
            });
        }
    }

    #[test]
    fn a_blocked_pane_is_never_typed_into() {
        with_app("blocked", "codex", AgentState::Blocked, |app, _, typed| {
            let id = queue(app);
            for _ in 0..3 {
                assert!(!app.tick_deliver());
                std::thread::sleep(Duration::from_millis(60));
            }
            assert_eq!(read(typed), "");
            assert_eq!(rec(app, &id).state, State::Queued);
        });
    }

    #[test]
    fn the_owner_typing_holds_a_typed_message_for_10_s() {
        with_app("owner", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            app.mail.owner_typed.insert(2, Instant::now());
            assert!(!app.tick_deliver());
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued));
            app.mail.owner_typed.insert(2, Instant::now().checked_sub(Duration::from_secs(11)).unwrap());
            assert!(app.tick_deliver());
            assert!(read_until(typed, |s| s.contains(&id)).contains(&id));
        });
    }

    #[test]
    fn delivered_is_written_before_the_hand_over_and_queued_again_on_failure() {
        with_app("failed", "codex", AgentState::Working, |app, home, _| {
            install_hook(home, ".codex", "codex");
            std::fs::create_dir_all(crate::hook::state_dir()).unwrap();
            std::fs::write(crate::mail::mailbox(2), "a file where the mailbox goes").unwrap();
            let id = queue(app);
            assert!(app.tick_deliver());
            let n = notes(&rec(app, &id));
            assert_eq!(n[1], (State::Delivered, Some("hook hand-over".into())));
            assert!(n[2].0 == State::Queued && n[2].1.as_deref().is_some_and(|e| e.starts_with("hook: ")), "{n:?}");
            assert!(!app.tick_deliver(), "a failed pane is not tried again at once");
            assert_eq!(rec(app, &id).events.len(), 3);
        });
    }

    #[test]
    fn a_hook_agent_gets_an_out_file_and_sent_marks_it_delivered() {
        with_app("hook", "codex", AgentState::Working, |app, home, _| {
            install_hook(home, ".codex", "codex");
            let id = queue(app);
            assert!(app.tick_deliver());
            let line = format!("{}\n", json!({ "decision": "block", "reason": crate::mail::framed(&rec(app, &id)) }));
            assert_eq!(std::fs::read_to_string(crate::mail::mailbox(2).join(format!("{id}.out"))).unwrap(), line);
            assert_eq!(crate::hook::run_for(2, "mail", "codex", b"{}").unwrap(), line, "the script hands it over as its answer");
            assert!(app.tick_deliver());
            let m = rec(app, &id);
            assert_eq!((m.state.clone(), m.via, m.events.last().unwrap().note.as_deref()), (State::Delivered, Some(Via::Hook), Some("claimed by the hook")));
        });
    }

    #[test]
    fn no_sent_within_3_s_of_idle_takes_it_back_and_types() {
        with_app("takeback", "codex", AgentState::Idle, |app, home, typed| {
            install_hook(home, ".codex", "codex");
            let id = queue(app);
            prompt(app);
            app.tick_deliver();
            let out = crate::mail::mailbox(2).join(format!("{id}.out"));
            assert!(out.exists());
            app.tick_deliver();
            std::thread::sleep(TAKE_BACK + Duration::from_millis(100));
            assert!(app.tick_deliver());
            assert!(!out.exists(), "taken back");
            assert_eq!(rec(app, &id).events.last().unwrap().note.as_deref(), Some("the hook did not take it"));
            app.tick_deliver();
            assert!(read_until(typed, |s| s.contains(&id)).contains(&id), "and typed");
            std::thread::sleep(CR_AFTER);
            app.tick_deliver();
            assert_eq!(rec(app, &id).via, Some(Via::Typed));
        });
    }

    #[test]
    fn a_mailbox_cleared_under_a_hand_over_queues_it_again() {
        with_app("cleared", "codex", AgentState::Working, |app, home, _| {
            install_hook(home, ".codex", "codex");
            let id = queue(app);
            assert!(app.tick_deliver());
            crate::hook::clear_state(2);
            assert!(app.tick_deliver());
            assert_eq!((rec(app, &id).state, rec(app, &id).events.last().unwrap().note.as_deref()), (State::Queued, Some("the hook's mailbox was cleared")));
            assert!(app.mail.delivery.hands.is_empty(), "the pane takes mail again");
        });
    }

    /// A listener under /tmp (a socket path over 104 bytes does not bind), held by this test process.
    fn listener(tag: &str) -> (std::os::unix::net::UnixListener, String) {
        let dir = format!("/tmp/nt-s3a-{}-{tag}", std::process::id());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = format!("{dir}/i.sock");
        (std::os::unix::net::UnixListener::bind(&path).unwrap(), path)
    }

    #[test]
    fn an_inbox_bound_outside_the_pane_is_not_used() {
        with_app("inbox-other", "claude", AgentState::Working, |app, home, _| {
            install_hook(home, ".claude", "claude");
            let (l, path) = listener("other");
            l.set_nonblocking(true).unwrap();
            std::fs::create_dir_all(crate::hook::state_dir()).unwrap();
            std::fs::write(crate::hook::state_dir().join("2.inbox"), format!("{path}\n")).unwrap();
            let mut other = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
            app.pane_mut(2).unwrap().pty.child_pid = Some(other.id());
            let id = queue(app);
            app.tick_deliver();
            assert!(crate::mail::mailbox(2).join(format!("{id}.out")).exists(), "delivered by hook");
            assert!(log().contains("pane 2: its recorded inbox is not its own; delivering by hook"));
            assert!(l.accept().is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock), "nothing sent to the socket");
            let _ = other.kill();
            let _ = other.wait();
            let _ = std::fs::remove_dir_all(Path::new(&path).parent().unwrap());
        });
    }

    #[test]
    fn an_inbox_bound_by_the_pane_gets_the_user_line() {
        with_app("inbox-own", "claude", AgentState::Working, |app, _, _| {
            let (l, path) = listener("own");
            std::fs::create_dir_all(crate::hook::state_dir()).unwrap();
            std::fs::write(crate::hook::state_dir().join("2.inbox"), format!("{path}\n")).unwrap();
            app.pane_mut(2).unwrap().pty.child_pid = Some(std::process::id());
            let got = std::thread::spawn(move || {
                use std::io::Read;
                let mut s = String::new();
                l.accept().unwrap().0.read_to_string(&mut s).unwrap();
                s
            });
            let id = queue(app);
            assert!(app.tick_deliver());
            let line = format!("{}\n", json!({ "type": "user", "message": { "role": "user", "content": crate::mail::framed(&rec(app, &id)) } }));
            assert_eq!(got.join().unwrap(), line);
            for _ in 0..200 {
                app.tick_deliver();
                if rec(app, &id).via.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!((rec(app, &id).state, rec(app, &id).via), (State::Delivered, Some(Via::Inbox)));
            let _ = std::fs::remove_dir_all(Path::new(&path).parent().unwrap());
        });
    }

    #[test]
    fn an_inbox_swapped_after_the_check_is_not_written() {
        let dir = format!("/tmp/nt-s3a-{}-swap", std::process::id());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = format!("{dir}/i.sock");
        // the pane: a listener of its own at the recorded path
        let mut pane = std::process::Command::new("/usr/bin/nc").args(["-lU", &path]).stdout(std::process::Stdio::null()).spawn().unwrap();
        for _ in 0..200 {
            if Path::new(&path).exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let root = pane.id() as i32;
        assert!(inbox_of(&path, root), "the pane's own listener passes the check");
        let (other, other_path) = listener("swap-target");
        std::fs::rename(&path, format!("{dir}/moved.sock")).unwrap();
        std::os::unix::fs::symlink(&other_path, &path).unwrap();
        let e = send_inbox(&path, b"x\n", root).unwrap_err();
        assert!(e.to_string().contains("not this pane's"), "{e}");
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut other.accept().unwrap().0, &mut got).unwrap();
        assert!(got.is_empty(), "nothing written to the socket it was swapped for");
        let _ = pane.kill();
        let _ = pane.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(Path::new(&other_path).parent().unwrap());
    }

    #[test]
    fn an_isolated_pane_never_gets_the_inbox() {
        with_app("inbox-isolated", "claude", AgentState::Working, |app, home, _| {
            install_hook(home, ".claude", "claude");
            let (l, path) = listener("isolated");
            l.set_nonblocking(true).unwrap();
            std::fs::create_dir_all(crate::hook::state_dir()).unwrap();
            std::fs::write(crate::hook::state_dir().join("2.inbox"), format!("{path}\n")).unwrap();
            app.pane_mut(2).unwrap().isolation.network = policy::Network::None;
            let id = queue(app);
            app.tick_deliver();
            assert!(crate::mail::mailbox(2).join(format!("{id}.out")).exists(), "delivered by hook");
            assert!(l.accept().is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock), "nothing sent to the socket");
            let _ = std::fs::remove_dir_all(Path::new(&path).parent().unwrap());
        });
    }

    #[test]
    fn a_strict_switch_holds_what_waited() {
        with_app("strict", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            policy::replace(policy::Policy { mode: Mode::Strict, ..Default::default() });
            assert!(app.tick_deliver());
            assert_eq!(rec(app, &id).state, State::Held(Hold::Mode));
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(read(typed), "");
        });
    }

    #[test]
    fn a_restart_requeues_an_unfinished_hand_over_and_leaves_a_pasted_one_delivered() {
        with_app("restart", "codex", AgentState::Blocked, |app, _, _| {
            let id = queue(app);
            app.mail.set(&id, State::Delivered, None, Some("hook hand-over".into()));
            crate::mail::mailbox_put(2, &id, "out", b"x\n").unwrap();
            crate::mail::mailbox_put(2, "01OTHER", "claim", b"x\n").unwrap();
            let pasted = queue(app);
            app.mail.set(&pasted, State::Delivered, None, Some("typing hand-over".into()));
            assert!(app.tick_deliver());
            assert_eq!(notes(&rec(app, &id)).last().unwrap(), &(State::Queued, Some("after a restart".into())));
            assert!(!crate::mail::mailbox(2).exists(), "nothing left from before");
            let m = rec(app, &pasted);
            assert_eq!((m.state.clone(), m.via, notes(&m).last().unwrap().1.as_deref()), (State::Delivered, Some(Via::Typed), Some("typed, not submitted")), "pasted already: never typed twice");
        });
    }

    /// A screen kept in tests/fixtures/prompts: a line `cursor ROW COL shown|hidden size COLSxROWS`, then the rows as
    /// `tmux capture-pane -p` printed them from the agent's own run.
    fn fixture(path: &Path) -> crate::term::Term {
        let text = std::fs::read_to_string(path).unwrap();
        let (head, screen) = text.split_once('\n').unwrap();
        let w: Vec<&str> = head.split(' ').collect();
        let (row, col): (u16, u16) = (w[1].parse().unwrap(), w[2].parse().unwrap());
        let (cols, rows) = w[5].split_once('x').unwrap();
        let (cols, rows): (u16, u16) = (cols.parse().unwrap(), rows.parse().unwrap());
        let mut t = crate::term::Term::new(cols, rows, 100);
        for (i, line) in screen.lines().take(rows as usize).enumerate() {
            t.feed(format!("\x1b[{};1H{line}", i + 1).as_bytes());
        }
        t.feed(format!("\x1b[{};{}H{}", row + 1, col + 1, if w[3] == "hidden" { "\x1b[?25l" } else { "" }).as_bytes());
        t
    }

    #[test]
    fn each_agents_captured_screens_are_typed_into_only_at_its_idle_prompt() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prompts");
        let mut agents: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        agents.sort();
        assert!(agents.len() >= 7, "{agents:?}");
        for agent in agents {
            let recorded = !crate::agents::get(&agent).unwrap().agent.idle_text.is_empty();
            let mut files: Vec<_> = std::fs::read_dir(root.join(&agent)).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "txt")).collect();
            files.sort();
            assert!(files.iter().any(|f| f.file_name().unwrap().to_string_lossy().starts_with("idle-")), "{agent}: an idle screen");
            for file in files {
                let name = file.file_stem().unwrap().to_string_lossy().into_owned();
                // a draft of the person's in the input is never typed after
                let want = recorded && name.starts_with("idle-") && !name.contains("half-typed");
                // whatever a hook says: the screen alone decides
                with_app(&format!("fixture-{agent}-{name}"), &agent, AgentState::Idle, |app, _, typed| {
                    let p = app.pane_mut(2).unwrap();
                    p.term = fixture(&file);
                    p.term.set_blocked_text(crate::agents::blocked_text(Some(&agent)));
                    // with no hook the screen alone says whether it asks
                    let asking = p.term.state() == AgentState::Blocked;
                    if ["idle-", "busy-", "home-"].iter().any(|k| name.starts_with(k)) {
                        assert!(!asking, "{agent}/{name}: not asking");
                    }
                    if (agent == "opencode" && name.starts_with("question-approval")) || (agent == "gemini" && name.starts_with("question-free-text")) {
                        assert!(asking, "{agent}/{name}: its dialog reads as asking");
                    }
                    p.term.set_hook_state(Some(AgentState::Idle));
                    if name.starts_with("idle-") {
                        assert!(!p.term.shows_question(), "{agent}/{name}: no numbered choice of a question");
                    }
                    if (name == "question-approval" && agent != "opencode") || (name == "question-trust" && ["copilot", "gemini"].contains(&agent.as_str())) {
                        assert!(p.term.shows_question(), "{agent}/{name}: its numbered choice is known");
                    }
                    let a = crate::agents::get(&agent).unwrap().agent;
                    assert_eq!(p.term.idle_prompt(&looks(&a)).is_some(), want, "{agent}/{name}: the prompt alone decides, not the question test");
                    if name.starts_with("question-") {
                        assert!(p.term.idle_prompt(&crate::term::Prompt { busy: &[], ..looks(&a) }).is_none(), "{agent}/{name}: the question took the cursor out of the prompt");
                    }
                    let id = queue(app);
                    app.tick_deliver();
                    if want {
                        assert!(read_until(typed, |s| s.contains(&id)).contains(&id), "{agent}/{name}: typed at its idle prompt");
                    } else {
                        std::thread::sleep(Duration::from_millis(60));
                        assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued), "{agent}/{name}: never typed");
                    }
                });
            }
        }
    }

    /// Claude Code 2.1.358's input and footer as it draws them, `said` above, the cursor after `input`.
    fn claude_shows(app: &mut App, said: &str, input: &str, footer: &str) {
        let rule = "\u{2500}".repeat(60);
        let col = 3 + input.chars().count();
        app.pane_mut(2).unwrap().term.feed(format!("\x1b[2J\x1b[H{said}\r\n{rule}\r\n\u{276f} {input}\r\n{rule}\r\n  {footer}\x1b[3;{col}H").as_bytes());
    }

    /// One look of the probe at pane 2, the hook's file read as it does.
    fn look(app: &mut App) -> AgentState {
        let found = crate::app::lifecycle::Probed { id: 2, fg: None, hook: crate::hook::read_state(2), session: None, key: [None, None], activity: None, free: false, cwd: None, mtimes: Vec::new() };
        let p = app.pane_mut(2).unwrap();
        p.apply_probe(found);
        p.term.tick_state();
        p.term.shown()
    }

    const AT_WORK: &str = "\u{23f5}\u{23f5} auto mode on (shift+tab to cycle) \u{b7} esc to interrupt";
    const AT_REST: &str = "\u{23f5}\u{23f5} auto mode on (shift+tab to cycle)";

    /// Pane 2 with a claude its hook calls `word`, the keys on it.
    fn with_claude(tag: &str, word: &str, f: impl FnOnce(&mut App, &Path)) {
        with_app(tag, "claude", AgentState::Working, |app, _, typed| {
            app.spaces[0].tabs[0].layout.focus(2);
            app.focus = crate::app::Focus::Panes;
            app.pane_mut(2).unwrap().term.set_blocked_text(crate::agents::blocked_text(Some("claude")));
            crate::hook::write_state(2, word).unwrap();
            f(app, typed);
        });
    }

    #[test]
    fn an_agent_stopped_with_escape_is_idle_though_no_hook_says_so() {
        let esc = |app: &mut App| app.key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Esc, crossterm::event::KeyModifiers::NONE));
        with_claude("escape", "working", |app, typed| {
            claude_shows(app, "\u{b7} Gallivanting\u{2026}", "", AT_WORK);
            assert_eq!(look(app), AgentState::Working);
            esc(app);
            assert_eq!(read_until(typed, |s| s.contains('\x1b')), "\x1b", "the key goes to the agent as before");
            assert_eq!(look(app), AgentState::Working, "its status line still says it works");
            // what it was asked comes back into the input
            claude_shows(app, "Interrupted", "Write 60 numbered lines", AT_REST);
            assert_eq!(look(app), AgentState::Working, "one look can fall between two redraws");
            assert_ne!(look(app), AgentState::Working, "back at its prompt");
            assert_eq!(crate::hook::read_state(2), Some(AgentState::Idle), "written where the hook writes, so its next word replaces it");
            crate::hook::write_state(2, "working").unwrap();
            assert_eq!((look(app), look(app), look(app)), (AgentState::Working, AgentState::Working, AgentState::Working), "the next prompt's word stands");
        });
        with_claude("escape-asks", "blocked", |app, _| {
            app.pane_mut(2).unwrap().term.feed("\x1b[2J\x1b[H Do you want to proceed?\r\n \u{276f} 1. Yes\r\n   2. No\r\n".as_bytes());
            assert_eq!(look(app), AgentState::Blocked);
            esc(app);
            claude_shows(app, "Interrupted", "", AT_REST);
            let _ = (look(app), look(app));
            assert_eq!(crate::hook::read_state(2), Some(AgentState::Idle), "a refused question ends the turn");
        });
        with_claude("escape-subagents", "working", |app, _| {
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            esc(app);
            claude_shows(app, "Interrupted", "", AT_REST);
            app.pane_mut(2).unwrap().activity = crate::hook::parse_activity("", &format!("a1\tgeneral-purpose\tdig\t{}\n", crate::hook::now()));
            assert_eq!((look(app), look(app), look(app)), (AgentState::Working, AgentState::Working, AgentState::Working), "its subagent works on");
            app.pane_mut(2).unwrap().activity = Default::default();
            assert_ne!(look(app), AgentState::Working, "and with the last one gone nothing does");
        });
    }

    fn press(app: &mut App, code: crossterm::event::KeyCode, modifiers: crossterm::event::KeyModifiers) {
        app.key(crossterm::event::KeyEvent::new(code, modifiers));
    }

    #[test]
    fn a_stop_is_seen_whatever_the_hook_said_last_and_however_the_key_is_typed() {
        use crossterm::event::{KeyCode::{Char, Esc}, KeyModifiers as M};
        const ASKS: &[u8] = "\x1b[2J\x1b[H Do you want to proceed?\r\n \u{276f} 1. Yes\r\n   2. No\r\n\x1b[?25l".as_bytes();
        let stopped = |app: &mut App, why: &str| {
            app.pane_mut(2).unwrap().term.feed(b"\x1b[?25h");
            claude_shows(app, "Interrupted", "", AT_REST);
            let _ = (look(app), look(app), look(app));
            assert_eq!(crate::hook::read_state(2), Some(AgentState::Idle), "{why}");
        };
        for (n, (code, mods)) in [(Char('c'), M::CONTROL), (Char('\u{441}'), M::CONTROL), (Char('['), M::CONTROL)].into_iter().enumerate() {
            with_claude(&format!("stop-key-{n}"), "working", |app, _| {
                claude_shows(app, "", "", AT_WORK);
                let _ = look(app);
                press(app, code, mods);
                stopped(app, &format!("{code:?} with Control"));
            });
        }
        with_claude("asks-unreported", "working", |app, _| {
            app.pane_mut(2).unwrap().term.feed(ASKS);
            let _ = look(app);
            press(app, Esc, M::NONE);
            stopped(app, "Claude Code reports a question seconds after it drew it");
        });
        with_claude("asks-answered", "blocked", |app, _| {
            app.pane_mut(2).unwrap().term.feed(ASKS);
            let _ = look(app);
            app.pane_mut(2).unwrap().term.feed(b"\x1b[?25h");
            claude_shows(app, "Running\u{2026}", "", AT_WORK);
            let _ = look(app);
            press(app, Esc, M::NONE);
            stopped(app, "allowed, and stopped while the tool ran: the word is still the question's");
        });
        with_claude("just-sent", "idle", |app, _| {
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            press(app, Esc, M::NONE);
            // a look that read the file before the hook wrote the turn's start
            let _ = look(app);
            crate::hook::write_state(2, "working").unwrap();
            stopped(app, "stopped before nerd saw the turn begin");
        });
        with_claude("paragraphs", "working", |app, _| {
            let rule = "\u{2500}".repeat(60);
            let shows = |app: &mut App, foot: &str| app.pane_mut(2).unwrap().term.feed(format!("\x1b[2J\x1b[H{rule}\r\n\u{276f} first\r\n\r\n  second\r\n{rule}\r\n  {foot}\x1b[4;9H").as_bytes());
            shows(app, AT_WORK);
            let _ = look(app);
            press(app, Esc, M::NONE);
            shows(app, AT_REST);
            let _ = (look(app), look(app));
            assert_eq!(crate::hook::read_state(2), Some(AgentState::Idle), "a draft of two paragraphs in the input");
        });
        with_claude("typed-after", "working", |app, _| {
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            press(app, Esc, M::NONE);
            claude_shows(app, "Interrupted", "", AT_REST);
            press(app, Char('n'), M::NONE);
            stopped(app, "a draft begun once it stopped changes nothing");
        });
        with_claude("rewind", "working", |app, _| {
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            press(app, Esc, M::NONE);
            app.pane_mut(2).unwrap().term.feed(b"\x1b[2J\x1b[H Rewind\r\n  (current)\r\n\x1b[?25l");
            press(app, crossterm::event::KeyCode::Down, M::NONE);
            press(app, crossterm::event::KeyCode::Enter, M::NONE);
            stopped(app, "a menu of its own opened after it stopped");
        });
    }

    #[test]
    fn an_agent_nobody_stopped_keeps_the_word_of_its_hook() {
        let key = |app: &mut App, code| app.key(crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE));
        use crossterm::event::KeyCode::{Enter, Esc};
        let working = |app: &mut App, why: &str| assert_eq!([look(app), look(app), look(app)], [AgentState::Working; 3], "{why}");
        with_claude("no-escape", "working", |app, _| {
            claude_shows(app, "", "", AT_REST);
            working(app, "a screen without its status line alone ends no turn");
            key(app, Esc);
            working(app, "nor does Escape at a prompt that showed no work");
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            key(app, Esc);
            working(app, "Escape closed a menu: it works on");
            app.pane_mut(2).unwrap().stopping.as_mut().unwrap().0 -= Duration::from_secs(60);
            claude_shows(app, "", "", AT_REST);
            working(app, "a key pressed long ago says nothing");
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            key(app, Esc);
            claude_shows(app, "", "go on", AT_REST);
            let _ = look(app);
            key(app, Enter);
            working(app, "the next prompt went in at once: its own hook speaks");
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            key(app, Esc);
            // what was queued goes in at once, and the person opens a menu that hides the status line
            key(app, crossterm::event::KeyCode::Char('/'));
            claude_shows(app, "", "/", "/clear  Clear conversation history");
            working(app, "typed while it worked on: Escape stopped nothing");
            claude_shows(app, "", "", AT_WORK);
            let _ = look(app);
            key(app, Esc);
            app.pane_type("/tmp/a.txt ");
            claude_shows(app, "", "/tmp/a.txt", "/tmp  no such command");
            working(app, "a path from the tree typed while it worked on");
        });
    }

    #[test]
    fn a_message_waits_for_the_prompt_mid_turn_says_so_once_and_goes_in_when_the_prompt_is_back() {
        with_app("mid-turn", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            let next = queue_text(app, "and then Y");
            app.pane_mut(2).unwrap().term.feed("\u{2022} Working (3s \u{2022} esc to interrupt)\r\n\r\n\u{203a} ".as_bytes());
            assert!(app.tick_deliver(), "the record says why it waits");
            assert!(!app.tick_deliver(), "once");
            std::thread::sleep(Duration::from_millis(60));
            for id in [&id, &next] {
                let m = rec(app, id);
                assert_eq!((m.state.clone(), m.waiting_note()), (State::Queued, Some(WAITING_FOR_PROMPT)), "every message of the pair says why");
                let why = |l: &&str| l.contains(&format!("message {id} ")) && l.ends_with(": queued (waiting for its prompt)");
                assert_eq!(log().lines().filter(why).count(), 1, "one line says why: {}", log());
            }
            assert_eq!(read(typed), "");
            let m = rec(app, &id);
            assert_eq!(m.since(), m.created, "a note is not a new state: the 24 h a queued message waits do not start again");
            // the turn ends: the busy line goes, the prompt stays
            app.pane_mut(2).unwrap().term.feed("\x1b[2J\x1b[H\u{203a} ".as_bytes());
            assert!(app.tick_deliver());
            assert!(read_until(typed, |s| s.contains(&id)).contains(&id));
            assert_eq!(rec(app, &id).waiting_note(), None);
        });
    }

    #[test]
    fn an_agent_with_no_idle_prompt_recorded_is_never_typed_into() {
        for agent in ["pi", "amp"] {
            with_app(&format!("no-prompt-{agent}"), agent, AgentState::Idle, |app, _, typed| {
                let id = queue(app);
                app.pane_mut(2).unwrap().term.feed("> \u{203a} \u{276f} ".as_bytes());
                assert!(app.tick_deliver());
                for _ in 0..3 {
                    assert!(!app.tick_deliver());
                }
                std::thread::sleep(Duration::from_millis(60));
                let m = rec(app, &id);
                assert_eq!((read(typed), m.state.clone(), m.waiting_note()), (String::new(), State::Queued, Some(WAITING_FOR_INBOX)), "{agent}");
                assert_eq!(log().matches(": queued (waiting for nerd inbox)").count(), 1, "{}", log());
            });
        }
    }

    #[test]
    fn a_draft_of_the_persons_in_the_input_is_never_typed_after() {
        with_app("draft", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            app.pane_mut(2).unwrap().term.feed("\u{203a} MYDRAFT half typed words".as_bytes());
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!((read(typed), rec(app, &id).waiting_note()), (String::new(), Some(WAITING_FOR_PROMPT)));
            // the person sends or clears it: the input is empty again
            app.pane_mut(2).unwrap().term.feed("\x1b[2K\r\u{203a} ".as_bytes());
            app.tick_deliver();
            assert!(read_until(typed, |s| s.contains(&id)).contains(&id));
        });
    }

    #[test]
    fn typing_into_another_pane_keeps_the_10_s_for_this_one() {
        with_app("owner-two-panes", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            app.mail.owner_typed.insert(2, Instant::now());
            app.mail.owner_typed.insert(1, Instant::now());
            assert!(!app.tick_deliver());
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued));
        });
    }

    #[test]
    fn a_typed_message_whose_own_text_has_blank_lines_or_busy_words_is_submitted() {
        for (tag, text) in [("paragraphs", "first paragraph\n\nsecond paragraph"), ("busy-words", "press esc to interrupt it\n\nthen go on")] {
            with_app(&format!("own-text-{tag}"), "codex", AgentState::Idle, |app, _, typed| {
                let t = &mut app.pane_mut(2).unwrap().term;
                t.feed(b"\x1b[?2004h");
                t.feed("\x1b[20;1H\u{203a} ".as_bytes());
                let id = queue_text(app, text);
                assert!(app.tick_deliver());
                read_until(typed, |s| s.contains("\x1b[201~"));
                // Codex draws the pasted text in its input, the input grown upward
                let drawn = crate::mail::framed(&rec(app, &id)).replace('\n', "\r\n  ");
                app.pane_mut(2).unwrap().term.feed(format!("\x1b[2J\x1b[16;1H\u{203a} {drawn}").as_bytes());
                std::thread::sleep(CR_AFTER + Duration::from_millis(20));
                app.tick_deliver();
                assert!(read_until(typed, |s| s.ends_with('\r')).ends_with('\r'), "{tag}: {}", app.pane(2).unwrap().term.screen().live_contents());
                assert_eq!(rec(app, &id).via, Some(Via::Typed), "{tag}");
            });
        }
    }

    #[test]
    fn a_typed_message_holding_a_file_tree_and_a_separator_is_submitted() {
        let text = format!("files:\n\u{2514}\u{2500}\u{2500} a.rs\n{}\nend", "\u{2500}".repeat(60));
        // each agent's mark and the indent it draws continuation rows with
        for (agent, mark, indent) in [("codex", "\u{203a} ", "  "), ("claude", "\u{276f} ", "  "), ("gemini", " > ", "   ")] {
            with_app(&format!("own-tree-{agent}"), agent, AgentState::Idle, |app, _, typed| {
                let t = &mut app.pane_mut(2).unwrap().term;
                t.feed(b"\x1b[?2004h");
                // the same shape in the conversation above does not stop the prompt being read before the paste
                t.feed(format!("{mark}{}\r\n\r\n\x1b[20;1H{mark}", text.replace('\n', &format!("\r\n{indent}"))).as_bytes());
                let id = queue_text(app, &text);
                assert!(app.tick_deliver(), "{agent}");
                read_until(typed, |s| s.contains("\x1b[201~"));
                let drawn = crate::mail::framed(&rec(app, &id)).replace('\n', &format!("\r\n{indent}"));
                app.pane_mut(2).unwrap().term.feed(format!("\x1b[2J\x1b[14;1H{mark}{drawn}").as_bytes());
                std::thread::sleep(CR_AFTER + Duration::from_millis(20));
                app.tick_deliver();
                assert!(read_until(typed, |s| s.ends_with('\r')).ends_with('\r'), "{agent}: {}", app.pane(2).unwrap().term.screen().live_contents());
                assert_eq!(rec(app, &id).via, Some(Via::Typed), "{agent}");
            });
        }
    }

    #[test]
    fn a_held_carriage_return_ends_once_an_idle_agent_waited_long_enough() {
        with_app("hold-bound", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            assert!(app.tick_deliver());
            let pasted = read_until(typed, |s| s.contains(&id));
            app.pane_mut(2).unwrap().term.feed(b"\x1b[2J\x1b[HWhich colour?\r\n> ");
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            assert!(app.mail.delivery.hands.contains_key(&2), "held");
            app.mail.delivery.hands.get_mut(&2).unwrap().at = Instant::now().checked_sub(HOLD_MAX + Duration::from_millis(1)).unwrap();
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), pasted, "never a carriage return");
            assert_eq!(notes(&rec(app, &id)).last().and_then(|n| n.1.clone()).as_deref(), Some("typed, not submitted"));
            assert!(log().contains("pane 2: a typed message waited 30 s for its prompt and was left in the input"), "{}", log());
            assert!(!app.mail.delivery.hands.contains_key(&2), "the pane takes mail again");
        });
    }

    #[test]
    fn opencodes_permission_dialog_is_never_typed_into_wherever_its_cursor_sits() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prompts/opencode/question-approval-cursor-in-dialog.txt");
        with_app("opencode-dialog", "opencode", AgentState::Idle, |app, _, typed| {
            let p = app.pane_mut(2).unwrap();
            p.term = fixture(&file);
            p.term.feed(b"\x1b[?25h");
            p.term.set_blocked_text(crate::agents::blocked_text(Some("opencode")));
            p.term.set_hook_state(None);
            assert_eq!(p.term.state(), AgentState::Blocked, "the dialog reads as asking");
            let id = queue(app);
            assert!(!app.tick_deliver());
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!((read(typed), rec(app, &id).state), (String::new(), State::Queued));
        });
    }

    #[test]
    fn a_message_a_hook_did_not_take_is_typed_only_at_the_prompt() {
        with_app("takeback-no-prompt", "codex", AgentState::Idle, |app, home, typed| {
            install_hook(home, ".codex", "codex");
            let id = queue(app);
            app.tick_deliver();
            app.tick_deliver();
            std::thread::sleep(TAKE_BACK + Duration::from_millis(100));
            assert!(app.tick_deliver());
            assert_eq!(rec(app, &id).events.last().unwrap().note.as_deref(), Some("the hook did not take it"));
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!((read(typed), rec(app, &id).waiting_note()), (String::new(), Some(WAITING_FOR_PROMPT)), "taken back, and waiting for the prompt");
            prompt(app);
            app.tick_deliver();
            assert!(read_until(typed, |s| s.contains(&id)).contains(&id), "typed once the prompt shows");
        });
    }

    #[test]
    fn the_carriage_return_waits_while_the_prompt_is_gone_after_the_paste() {
        with_app("prompt-left", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            assert!(app.tick_deliver());
            let pasted = read_until(typed, |s| s.contains(&id));
            // a form of the agent's that nerd does not know, drawn in a box as the captured ones are: the cursor leaves the prompt
            app.pane_mut(2).unwrap().term.feed("\r\n\r\n\u{256d}\u{2500}\u{2500}\u{256e}\r\n\u{2502} Which colour do you prefer?\r\n\u{2502} > ".as_bytes());
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), pasted, "no carriage return into the form");
            assert!(log().contains("pane 2: the agent's prompt left the screen before a typed message was submitted"), "{}", log());
            app.pane_mut(2).unwrap().term.feed("\x1b[2J\x1b[H\u{203a} ".as_bytes());
            app.tick_deliver();
            assert!(read_until(typed, |s| s.ends_with('\r')).ends_with('\r'));
            assert_eq!(rec(app, &id).via, Some(Via::Typed));
        });
        with_app("prompt-left-agent-gone", "codex", AgentState::Idle, |app, _, typed| {
            let id = queue(app);
            prompt(app);
            assert!(app.tick_deliver());
            let pasted = read_until(typed, |s| s.contains(&id));
            app.pane_mut(2).unwrap().term.feed(b"\x1b[2J\x1b[H$ ");
            let front = app.pane(2).unwrap().pty.foreground().unwrap();
            app.pane_mut(2).unwrap().pty.child_pid = Some(front as u32);
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), pasted, "no carriage return into the shell");
            assert_eq!(notes(&rec(app, &id)).last().and_then(|n| n.1.clone()).as_deref(), Some("typed, not submitted"));
            assert!(!app.mail.delivery.hands.contains_key(&2), "the pane takes mail again");
        });
    }

    #[test]
    fn opencodes_busy_words_inside_a_typed_message_do_not_hold_its_enter() {
        with_app("opencode-own-words", "opencode", AgentState::Idle, |app, _, typed| {
            let t = &mut app.pane_mut(2).unwrap().term;
            t.feed(b"\x1b[?2004h\x1b[21;1H  \xe2\x94\x83  Build \xc2\xb7 Big Pickle OpenCode\x1b[22;1H   ~/proj\x1b[20;1H  \xe2\x94\x83  ");
            let id = queue_text(app, "please esc interrupt nothing \u{2b1d}\n\nsecond");
            assert!(app.tick_deliver());
            read_until(typed, |s| s.contains("\x1b[201~"));
            // OpenCode draws every row of its input behind its frame, the input grown upward
            let rows: Vec<String> = crate::mail::framed(&rec(app, &id)).lines().map(|l| format!("  \u{2503}  {}", l.chars().take(70).collect::<String>())).collect();
            let t = &mut app.pane_mut(2).unwrap().term;
            t.feed(b"\x1b[16;1H\x1b[J");
            t.feed(format!("{}\x1b[21;1H  \u{2503}  Build \u{b7} Big Pickle OpenCode\x1b[22;1H   ~/proj\x1b[19;13H", rows.join("\r\n")).as_bytes());
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            assert!(read_until(typed, |s| s.ends_with('\r')).ends_with('\r'), "{}", app.pane(2).unwrap().term.screen().live_contents());
            assert_eq!(rec(app, &id).via, Some(Via::Typed));
        });
    }

    /// Claude Code idle in a 31-column pane, as a live check showed it: the input between two rules, the footer below.
    fn small_claude(app: &mut App) {
        let rule = "\u{2500}".repeat(30);
        let mut t = crate::term::Term::new(31, 20, 100);
        t.feed(format!("\x1b[?2004h\u{23fa} PONG\r\n\x1b[15;1H{rule}\r\n\u{276f} \r\n{rule}\r\n  [STATUS]   Fable 5.2 (med\u{2026}\r\n  \u{23f5}\u{23f5} auto mode on\x1b[16;3H").as_bytes());
        let p = app.pane_mut(2).unwrap();
        p.term = t;
        p.term.set_blocked_text(crate::agents::blocked_text(Some("claude")));
    }

    #[test]
    fn a_message_taller_than_the_input_is_submitted_when_its_end_is_at_the_cursor() {
        with_app("scrolled-input", "claude", AgentState::Idle, |app, _, typed| {
            small_claude(app);
            let id = queue_text(app, "case11d: reply with only PONG11D");
            assert!(app.tick_deliver());
            read_until(typed, |s| s.contains("\x1b[201~"));
            // the input scrolled: its mark is gone, a "more" line above the message's last rows, the cursor after them
            let mut rows: Vec<String> = Vec::new();
            for line in crate::mail::framed(&rec(app, &id)).lines() {
                let cs: Vec<char> = line.chars().collect();
                rows.extend(cs.chunks(29).map(|c| format!("  {}", c.iter().collect::<String>())));
            }
            let last = &rows[rows.len() - 4..];
            let rule = "\u{2500}".repeat(30);
            let col = last[3].chars().count() + 1;
            let screen = format!("\x1b[2J\x1b[1;1H\u{23fa} PONG\x1b[11;1H\u{2500}\u{2500}\u{2500} \u{2191} 3 more {}\r\n{}\r\n{rule}\r\n  [STATUS]   Fable 5.2 (med\u{2026}\r\n  \u{23f5}\u{23f5} auto mode on\x1b[15;{col}H", "\u{2500}".repeat(17), last.join("\r\n"));
            app.pane_mut(2).unwrap().term.feed(screen.as_bytes());
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            assert!(read_until(typed, |s| s.ends_with('\r')).ends_with('\r'), "{}", app.pane(2).unwrap().term.screen().live_contents());
            assert_eq!(rec(app, &id).via, Some(Via::Typed));
        });
        with_app("scrolled-input-dialog", "claude", AgentState::Idle, |app, _, typed| {
            small_claude(app);
            let id = queue_text(app, "case11e: reply with only PONG11E");
            assert!(app.tick_deliver());
            let pasted = read_until(typed, |s| s.contains("\x1b[201~"));
            // a view the agent drew over its input, cursor shown, its row not ending with the message
            app.pane_mut(2).unwrap().term.feed(b"\x1b[2J\x1b[1;1HWhich colour?\r\n\r\n> ");
            std::thread::sleep(CR_AFTER + Duration::from_millis(20));
            app.tick_deliver();
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(read(typed), pasted, "held");
            assert_eq!(rec(app, &id).via, None);
        });
    }

    #[test]
    fn a_closed_pane_leaves_no_time_the_owner_typed_behind() {
        with_app("owner-closed", "codex", AgentState::Idle, |app, _, _| {
            app.mail.owner_typed.insert(2, Instant::now());
            app.mail.owner_typed.insert(1, Instant::now());
            app.drop_pane(2, None);
            assert!(app.pane(2).is_none());
            assert_eq!(app.mail.owner_typed.keys().copied().collect::<Vec<_>>(), [1]);
        });
    }

    #[test]
    fn a_dialogs_words_said_in_prose_do_not_mark_the_pane_as_asking() {
        for (agent, words) in [("opencode", "Next: Permission required for the tests"), ("gemini", "I can Answer Questions about it")] {
            let mut t = crate::term::Term::new(80, 24, 0);
            t.set_blocked_text(crate::agents::blocked_text(Some(agent)));
            t.feed(words.as_bytes());
            assert_ne!(t.state(), AgentState::Blocked, "{agent}");
        }
    }
}
