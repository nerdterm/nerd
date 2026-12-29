//! Force Quit of the terminal app the server was started from: macOS counts the broker, the shells and the agents as that
//! app's and sends them SIGTERM. The broker stays and most shells ignore it; the agents end, and each is resumed.

use super::*;

/// How long an agent has to end after the signal; one still there then outlived it.
const LEAVING: Duration = Duration::from_secs(20);
/// An agent the process table saw leave this long before the word came ended of the same signal.
const JUST_LEFT: Duration = Duration::from_secs(3);
/// The process table an agent was last seen in can be this old when it is read.
// ceiling: one from a `ps` that hung is older; the broker saying when its `ps` began would tell.
const TABLE_AGE: Duration = Duration::from_secs(2);
/// A shell that ends this soon after the word ended of the signal (fish does): its pane stays, with a shell again.
const SHELLS_LEAVE: Duration = Duration::from_secs(5);

/// The last word of the signal, and the panes given a shell since.
pub struct Word {
    at: Instant,
    shells: HashSet<PaneId>,
}

/// A pane whose agent the signal ends: its session, kept for a snapshot too until the agent runs again.
pub struct Cut {
    pub(super) session: (String, String),
    /// The agent was certainly in front then: what the person typed later may be at the shell's prompt.
    since: Instant,
    until: Instant,
    /// The last process table held nobody with this session.
    pub(super) free: bool,
    /// Its line is typed, or never will be: only the snapshot still needs this.
    done: bool,
}

impl Cut {
    pub(super) fn new(session: (String, String), since: Instant) -> Self {
        Cut { session, since, until: Instant::now() + LEAVING, free: false, done: false }
    }

    /// The same wait in the build an Update starts; `over`: nothing is to be typed any more.
    pub(super) fn carried(session: (String, String), over: bool) -> Self {
        Cut { done: over, ..Cut::new(session, Instant::now()) }
    }

    /// A new shell is in the pane: a line typed into the old one, which was ending, went with it, and the process table
    /// is from before.
    // ceiling: after an Update the time the person typed is not known, so their pane is resumed too, at the new shell's empty prompt; carrying that time would tell.
    pub(super) fn afresh(&mut self) {
        (self.done, self.free) = (false, false);
    }

    /// Nothing is to be typed: it is done, or the person typed there since the agent was last seen.
    pub(super) fn over(&self, typed: Option<&Instant>) -> bool {
        self.done || typed.is_some_and(|t| *t > self.since)
    }
}

impl App {
    /// The broker had SIGTERM: remember whose sessions were open. A pane already waited for keeps its first moment.
    pub fn agents_cut(&mut self) {
        let now = Instant::now();
        self.word = Some(Word { at: now, shells: HashSet::new() });
        for p in self.all_panes_mut() {
            let again = p.agent.is_some() && p.agent_session.is_some();
            if let Some(cut) = p.cut.as_mut().filter(|c| !(c.done && again)) {
                cut.until = now + LEAVING;
                if cut.done {
                    // ceiling: its line may still wait in the shell's input, so it is not typed a second time; the session stays saved.
                    crate::log::info(&format!("pane {}: signalled again before {} was back; not resumed a second time", p.id, cut.session.0));
                }
                continue;
            }
            let left = p.left.take().filter(|(_, at)| at.elapsed() < JUST_LEFT).map(|(s, _)| s);
            let session = if p.agent.is_some() { p.agent_session.clone().or(p.awaited.clone()) } else { left };
            p.cut = session.map(|s| Cut::new(s, p.seen.unwrap_or(now).checked_sub(TABLE_AGE).unwrap_or(now)));
        }
    }

    /// How long ago the word came, for the build an Update starts.
    pub fn signalled_ms_ago(&self) -> Option<u64> {
        self.word.as_ref().map(|w| w.at.elapsed().as_millis() as u64)
    }

    pub(super) fn signalled(&mut self, ms_ago: Option<u64>) {
        self.word = ms_ago.and_then(|ms| Instant::now().checked_sub(Duration::from_millis(ms))).map(|at| Word { at, shells: HashSet::new() });
    }

    /// Whether this pane's process, which just left, ended of the signal; said once a word, so a shell that never stays
    /// up is not started again and again.
    pub(super) fn left_of_the_signal(&mut self, id: PaneId) -> bool {
        let typed = self.mail.owner_typed.get(&id).copied();
        self.word.as_mut().is_some_and(|w| w.at.elapsed() < SHELLS_LEAVE && typed.is_none_or(|t| t < w.at) && w.shells.insert(id))
    }

    /// Types the resume line of each agent that ended of the signal, once its shell has the terminal back. Nothing is
    /// typed where the person typed since the agent was last seen, or when the line is not one they confirmed.
    // ceiling: a shell waiting in its own `read` has the terminal too and takes the line as the answer; telling it from a prompt needs shell integration.
    pub fn tick_cut(&mut self) {
        let now = Instant::now();
        let typed: HashMap<PaneId, Instant> = if self.all_panes().any(|p| p.cut.is_some()) { self.mail.owner_typed.clone() } else { return };
        for p in self.all_panes_mut() {
            let (id, there) = (p.id, p.agent.is_some());
            let Some(cut) = &mut p.cut else { continue };
            let (agent, session) = &cut.session;
            let kept = |why: &str| crate::log::info(&format!("pane {id}: {agent} session {session} not resumed after the signal: {why}"));
            if cut.done {
                if now >= cut.until {
                    p.cut = None;
                }
                continue;
            }
            if now >= cut.until {
                if !there {
                    kept("within 20 s its session was not free or its shell not back");
                }
                p.cut = None;
                continue;
            }
            if cut.over(typed.get(&id)) {
                kept("the pane was typed into");
                cut.done = true;
                continue;
            }
            if there || !cut.free || p.pty.starting() {
                continue;
            }
            let shell = p.pty.shell_pid().map(|s| s as i32);
            if shell.is_none() || p.pty.foreground() != shell {
                continue;
            }
            let line = crate::agents::get(agent).filter(crate::hook::resume_confirmed).and_then(|m| m.resume_argv(session)).as_deref().and_then(super::lifecycle::restore_line);
            let Some(line) = line else {
                kept("it has no confirmed resume line");
                cut.done = true;
                continue;
            };
            crate::log::info(&format!("pane {id}: {agent} session {session} resumed after the signal; typed: {}", line.trim_end()));
            (cut.done, cut.until) = (true, now + LEAVING);
            p.pty.write(line.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{agent_pane, with_one_space};
    use super::*;

    fn app(change: impl FnOnce(&mut Pane)) -> App {
        let mut app = with_one_space();
        let mut pane = agent_pane(&app, 1, Default::default());
        pane.agent_session = Some(("claude".into(), "1".into()));
        change(&mut pane);
        app.spaces[0].tabs[0].panes.insert(1, pane);
        app
    }

    fn waited(app: &App) -> bool {
        app.pane(1).unwrap().cut.as_ref().is_some_and(|c| !c.done)
    }

    fn saved(app: &App) -> Option<(String, String)> {
        app.snapshot().spaces.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.panes).find(|p| p.id == 1).unwrap().session()
    }

    fn left(ago: Duration) -> impl FnOnce(&mut Pane) {
        move |p| {
            (p.agent, p.agent_session) = (None, None);
            p.left = Some((("claude".into(), "1".into()), Instant::now() - ago));
            p.seen = Some(Instant::now() - ago - Duration::from_secs(1));
        }
    }

    #[test]
    fn a_pane_typed_into_or_whose_agent_outlived_the_signal_is_left_alone() {
        let mut a = app(|_| ());
        a.agents_cut();
        a.tick_cut();
        assert!(waited(&a), "its agent has not left yet");
        a.mail.owner_typed.insert(1, Instant::now());
        a.tick_cut();
        assert!(!waited(&a), "typed into");
        (a.pane_mut(1).unwrap().agent, a.pane_mut(1).unwrap().agent_session) = (None, None);
        a.tick_cut();
        assert!(saved(&a).is_some(), "a stop now still saves its session");
        let mut a = app(|_| ());
        a.agents_cut();
        a.pane_mut(1).unwrap().cut.as_mut().unwrap().until = Instant::now();
        a.tick_cut();
        assert!(!waited(&a), "it outlived the signal");
        a.agents_cut();
        a.pane_mut(1).unwrap().cut.as_mut().unwrap().done = true;
        a.agents_cut();
        assert!(waited(&a), "resumed, and signalled again");
    }

    #[test]
    fn an_agent_seen_leaving_just_before_the_word_came_is_waited_for_unless_the_person_typed_since() {
        let mut a = app(left(Duration::from_secs(1)));
        a.agents_cut();
        a.tick_cut();
        assert!(waited(&a));
        // Typed at the prompt before the word came: the line would join it and run.
        let mut a = app(left(Duration::from_secs(1)));
        a.mail.owner_typed.insert(1, Instant::now() - Duration::from_millis(500));
        a.agents_cut();
        a.tick_cut();
        assert!(!waited(&a));
        let mut a = app(left(JUST_LEFT));
        a.agents_cut();
        assert!(!waited(&a), "one that left before is not");
    }

    #[test]
    fn a_second_signal_keeps_the_first_moment_and_types_nothing_twice() {
        let mut a = app(left(Duration::from_secs(1)));
        a.agents_cut();
        a.pane_mut(1).unwrap().cut.as_mut().unwrap().done = true;
        let since = a.pane(1).unwrap().cut.as_ref().unwrap().since;
        a.agents_cut();
        let cut = a.pane(1).unwrap().cut.as_ref().unwrap();
        assert!(cut.since == since && cut.done);
    }

    #[test]
    fn a_snapshot_keeps_the_session_of_an_agent_the_signal_ended() {
        let mut a = app(left(Duration::from_secs(1)));
        a.agents_cut();
        assert_eq!(saved(&a), Some(("claude".into(), "1".into())));
        a.pane_mut(1).unwrap().cut.as_mut().unwrap().done = true;
        a.pane_mut(1).unwrap().agent = Some("claude".into());
        a.tick_cut();
        assert!(saved(&a).is_some(), "resumed, its hook has not said the session yet");
    }

    #[test]
    fn a_pane_whose_shell_ends_of_the_signal_is_told_from_one_the_person_closed_and_only_once() {
        let mut a = app(|_| ());
        assert!(!a.left_of_the_signal(1), "no word came");
        a.agents_cut();
        assert!(a.left_of_the_signal(1));
        assert!(!a.left_of_the_signal(1), "the shell put back left at once too");
        a.agents_cut();
        a.mail.owner_typed.insert(1, Instant::now());
        assert!(!a.left_of_the_signal(1), "`exit` typed after the word");
    }

    #[test]
    fn a_look_without_a_process_table_keeps_the_session_and_one_that_shows_the_agent_gone_clears_it() {
        let found = |fg| super::super::lifecycle::Probed { id: 1, fg, hook: None, session: None, key: [None, None], activity: None, free: false, cwd: None, mtimes: Vec::new() };
        // As after an Update: the session is known, the agent not seen yet.
        let mut a = app(|p| p.agent = None);
        a.apply_foregrounds(vec![found(None)]);
        assert!(saved(&a).is_some(), "the broker is gone, so nothing was looked up");
        a.apply_foregrounds(vec![found(Some(crate::detect::Foreground { pid: 1, argv: vec!["zsh".into()], agent: None, command: "zsh".into() }))]);
        assert!(saved(&a).is_none());
    }
}
