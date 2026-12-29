//! Process-launch broker: the one piece of nerd outside the sandbox, so panes still get network: the first starts before the daemon applies Seatbelt, and after an Update the older one starts this build's; the master fd comes back over SCM_RIGHTS, so the broker itself never sees pane I/O.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, IoSlice, IoSliceMut, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use nix::sys::signal::Signal;
use nix::sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags};
use portable_pty::{CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};
use serde::{Deserialize, Serialize};

use crate::bell::Bell;

/// Whoever doesn't leave after SIGHUP gets SIGKILL.
const GRACE: Duration = Duration::from_millis(250);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// One said it had SIGTERM, and the app has not taken that yet.
static TERMINATED: AtomicBool = AtomicBool::new(false);
/// Why nothing starts once every broker is gone, and the way back: an Update keeps a dead broker.
pub const GONE_WHY: &str = "nerd can start no more programs; choose Stop this server… in the menu, then start nerd again";
/// This-folder-only panes' own temp folders, each removed when its pane's process ends or the broker leaves.
static TEMPS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// A link put in its place goes, never what it points at.
fn remove_temp(d: &std::path::Path) {
    let _ = std::fs::remove_dir_all(d);
    TEMPS.lock().unwrap_or_else(|e| e.into_inner()).retain(|t| t != d);
}

/// How long a pane waits for its spawn's answer: under heavy load a live broker's fork and exec take seconds.
pub fn spawn_wait() -> Duration {
    static WAIT: OnceLock<Duration> = OnceLock::new();
    // Test aid, like NERD_BROKER_DELAY_MS: a test of a silent broker waits less.
    *WAIT.get_or_init(|| std::env::var("NERD_BROKER_WAIT_MS").ok().and_then(|s| s.parse::<u64>().ok()).map_or(Duration::from_secs(30), |ms| Duration::from_millis(ms.clamp(1, 600_000))))
}

/// The minute between two tries to start this build's broker.
fn renew_every() -> Duration {
    static EVERY: OnceLock<Duration> = OnceLock::new();
    // Test aid, like NERD_BROKER_WAIT_MS.
    *EVERY.get_or_init(|| std::env::var("NERD_BROKER_RENEW_MS").ok().and_then(|s| s.parse().ok()).map_or(Duration::from_secs(60), Duration::from_millis))
}

/// No broker lives: nothing can be started any more.
pub fn gone() -> bool {
    handle().is_some_and(|b| b.is_gone())
}

/// Why a pane was not started when its broker ended or stayed silent.
pub fn why_not() -> &'static str {
    if gone() { GONE_WHY } else { "the broker did not answer" }
}

/// A broker had SIGTERM since the last call.
pub fn take_terminated() -> bool {
    TERMINATED.swap(false, SeqCst)
}

#[derive(Serialize, Deserialize)]
pub enum Req {
    Spawn {
        id: usize,
        argv: Vec<String>,
        cwd: PathBuf,
        cols: u16,
        rows: u16,
        env: Vec<(String, String)>,
    },
    Resize { id: usize, cols: u16, rows: u16 },
    Kill { id: usize },
    Ps,
    /// A plugin: no pty, its own session, its own ids and exit notice.
    Exec {
        id: usize,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cwd: PathBuf,
    },
    StopExec { id: usize },
}

/// `Spawned` arrives together with the master descriptor in SCM_RIGHTS.
#[derive(Serialize, Deserialize)]
pub enum Rep {
    Spawned { id: usize, pid: u32 },
    Exited {
        id: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        how: Option<String>,
    },
    Error { id: usize, message: String },
    Ps { text: String },
    Started { id: usize, pid: u32 },
    ExecFailed { id: usize, message: String },
    ExecExited {
        id: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        how: Option<String>,
    },
    /// It had SIGTERM and stays; an older daemon skips the line.
    Terminated { by: String },
}

/// What this build's broker understands; a handover carries the adopted broker's, 0 before `Exec` existed.
pub const PROTOCOL: u32 = 1;

/// What the broker says about a plugin it launched.
pub enum ExecNote {
    Started { id: usize, pid: i32 },
    Failed { id: usize, message: String },
    /// `how`: None from an older broker.
    Exited { id: usize, how: Option<String> },
}

/// A pane's process left: its id, and how (None from an older broker).
pub type Exit = (usize, Option<String>);

/// The broker's answer to `Req::Spawn` for a pane id: its pid (None for 0) and master, or why not.
pub type Spawned = (usize, Result<(Option<u32>, OwnedFd), String>);

/// A process that starts panes and plugins. After an Update this build's is the current one, and an older one stays for
/// what it already runs. Whoever runs something on one holds it: only a broker nobody holds is let go.
pub struct Broker {
    /// None: its socket did not carry over an Update. Locked for a whole request, so two never mix.
    req: Mutex<Option<Arc<UnixStream>>>,
    ps_reply: Mutex<Receiver<String>>,
    /// 0: a handover from a build that did not record it.
    pub pid: i32,
    pub protocol: u32,
    /// Its connection ended: what it was still starting will never be answered.
    gone: AtomicBool,
    /// It said something to this server, so it serves.
    answered: AtomicBool,
    /// nerd let it go: its end is no news.
    retired: AtomicBool,
    /// What it runs now besides panes, so they can be told gone if it goes.
    execs: Mutex<Vec<usize>>,
}

/// Where every broker's words go.
#[derive(Clone)]
pub struct Wires {
    /// Exit notices, from the first one on, so none is lost before a pane is adopted.
    pub exits: Sender<Exit>,
    pub notes: Sender<ExecNote>,
    pub spawns: Sender<Spawned>,
    pub bell: Bell,
}

/// Every broker, the oldest first. Only the server's loop changes it: a handover names brokers by their place in it.
static ALL: Mutex<Vec<Arc<Broker>>> = Mutex::new(Vec::new());
/// The first try after an Update is not over: plugins wait for it.
static HOLDING: AtomicBool = AtomicBool::new(false);
static RENEWAL: Mutex<Option<Renewal>> = Mutex::new(None);
/// The helper a try waits for: its id, its pid once the older broker says it (-1: it will not connect), and why not.
static HELPER: Mutex<(usize, i32, String)> = Mutex::new((0, 0, String::new()));
/// Pane ids from here up are helpers an older broker runs for us, never panes.
const HELPER_IDS: usize = usize::MAX / 2;
/// How long the helper has to connect back.
const HELPER_WAIT: Duration = Duration::from_secs(10);
/// Tries to start this build's broker after an Update.
const TRIES: u32 = 5;
/// Between two looks at the older brokers.
const LOOK: Duration = Duration::from_secs(1);

/// What the loop does about brokers after an Update.
struct Renewal {
    tried: u32,
    /// When the next try is due; None once one succeeded or the last failed.
    next: Option<Instant>,
    under_way: Option<Receiver<std::io::Result<(UnixStream, i32)>>>,
    looked: Instant,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn all() -> Vec<Arc<Broker>> {
    lock(&ALL).clone()
}

/// The newest living broker of `all`, else the newest dead one: an Update hands over even that.
pub fn current(all: &[Arc<Broker>]) -> Option<Arc<Broker>> {
    all.iter().rev().find(|b| !b.is_gone()).or(all.last()).cloned()
}

/// The place in `older` of the broker something runs on; None: on the current one.
pub fn place(older: &[Arc<Broker>], on: Option<&Arc<Broker>>) -> Option<usize> {
    older.iter().position(|b| on.is_some_and(|on| Arc::ptr_eq(on, b)))
}

/// The counterpart of `place` in what `adopt` returned: the current one is its last.
pub fn placed(brokers: &[Arc<Broker>], at: Option<usize>) -> Option<Arc<Broker>> {
    at.and_then(|i| brokers.get(i)).or(brokers.last()).cloned()
}

/// Where new panes go.
pub fn handle() -> Option<Arc<Broker>> {
    current(&lock(&ALL))
}

/// Where plugins and one-off runs go: None while the current broker is gone, or too old to run them.
pub fn exec_handle() -> Option<Arc<Broker>> {
    handle().filter(|b| !b.is_gone() && b.protocol >= 1)
}

/// After an Update, until the first try to start this build's broker is over.
pub fn holding() -> bool {
    HOLDING.load(SeqCst)
}

/// Every broker's pid, or this process's own for one not known: panes descend from one of them.
pub fn pids() -> Vec<i32> {
    let me = std::process::id() as i32;
    let all = lock(&ALL);
    if all.is_empty() { vec![me] } else { all.iter().map(|b| if b.pid == 0 { me } else { b.pid }).collect() }
}

/// A process no pane wants: its answer does not say which broker started it.
pub fn drop_late(id: usize) {
    all().iter().for_each(|b| b.kill(id));
}

/// An older broker opens a hidden pane running this build's broker, which connects back once. Only the pid the older one
/// reports is accepted: a plugin allowed the network could read the token from the helper's environment and reach the
/// socket, and whoever is accepted vouches for every pane's and plugin's pid.
fn start_beside(old: &Broker) -> std::io::Result<(UnixStream, i32)> {
    let path = crate::session::exec_socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let mut raw = [0u8; 16];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut raw)?;
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as usize).unwrap_or(0);
    let id = HELPER_IDS + nanos;
    *lock(&HELPER) = (id, 0, String::new());
    // The hooks know a pane by an ancestor whose arguments end in ` --broker`: nothing may follow it.
    let argv = [std::env::current_exe()?.to_string_lossy().into_owned(), "--broker".into()];
    let env = vec![
        ("NERD_BROKER_SOCK".into(), path.to_string_lossy().into_owned()),
        ("NERD_BROKER_TOKEN".into(), token.clone()),
        ("NERD_BROKER_SERVER".into(), std::process::id().to_string()),
    ];
    let cwd = crate::paths::home().unwrap_or_else(|| PathBuf::from("/"));
    let got = old.spawn(id, &argv, &cwd, 80, 24, env).and_then(|()| {
        let helper = || lock(&HELPER).1;
        let until = Instant::now() + spawn_wait();
        while helper() == 0 && !old.is_gone() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let pid = helper();
        if pid == 0 {
            return Err(std::io::Error::other("the older broker did not answer"));
        }
        accept_helper(&listener, &token, helper, Instant::now() + HELPER_WAIT).map(|s| (s, pid)).ok_or_else(|| {
            let why = std::mem::take(&mut lock(&HELPER).2);
            std::io::Error::other(if why.is_empty() { "it did not connect".into() } else { why })
        })
    });
    let _ = std::fs::remove_file(&path);
    if got.is_err() {
        old.kill(id);
    }
    got
}

/// The older broker's word on a helper.
fn helper_said(id: usize, pid: i32, why: String) {
    let mut h = lock(&HELPER);
    if h.0 == id {
        *h = (id, pid, why);
    }
}

/// The one connection from the helper's pid that says the token; anything else is dropped unread.
fn accept_helper(listener: &std::os::unix::net::UnixListener, token: &str, helper: impl Fn() -> i32, deadline: Instant) -> Option<UnixStream> {
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((s, _)) => {
                let peer = nix::sys::socket::getsockopt(&s, nix::sys::socket::sockopt::LocalPeerPid).unwrap_or(0);
                // The old broker's answer can come a moment after the helper connects.
                while helper() == 0 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if peer > 0 && peer == helper() && knows(&s, token) {
                    return Some(s);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if helper() < 0 {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
    None
}

/// The first line must be the token, within a second.
fn knows(s: &UnixStream, token: &str) -> bool {
    if s.set_nonblocking(false).is_err() || s.set_read_timeout(Some(Duration::from_secs(1))).is_err() {
        return false;
    }
    let mut line = String::new();
    let ok = BufReader::new(s).read_line(&mut line).is_ok() && line.trim_end() == token;
    ok && s.set_read_timeout(None).is_ok()
}

/// Must be called by the daemon before `sandbox::apply`.
pub fn start(w: &Wires) -> std::io::Result<()> {
    let (mine, theirs) = UnixStream::pair()?;
    let exe = std::env::current_exe()?;
    let fd = theirs.as_raw_fd();
    let mut cmd = crate::spawn::cmd(exe);
    cmd.arg("--broker")
        .env("NERD_BROKER_FD", "3")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::spawn::pass(&mut cmd, fd, 3);
    let mut child = cmd.spawn()?;
    drop(theirs);
    join(Some(mine), child.id() as i32, PROTOCOL, w);
    // Without wait(), a broker that dies early would stay a zombie.
    std::thread::spawn(move || match child.wait() {
        Ok(s) => crate::log::warn(&format!("broker exited ({})", std_how(s))),
        Err(e) => crate::log::warn(&format!("broker exited (not seen how: {e})")),
    });
    Ok(())
}

/// The brokers of a handover, the current one last, returned in the order given: panes name theirs by its place. Must
/// come before any socket accepts, or a peer in a pane is judged with no broker known.
pub fn adopt(refs: &[crate::session::BrokerRef], w: &Wires) -> Vec<Arc<Broker>> {
    let take = |fd: RawFd| -> std::io::Result<UnixStream> {
        nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC))?;
        // SAFETY: the build before left it open for this one, and nothing else here takes it.
        Ok(unsafe { UnixStream::from_raw_fd(fd) })
    };
    let adopted: Vec<Arc<Broker>> = refs
        .iter()
        .map(|r| {
            let sock = take(r.fd).map_err(|e| crate::log::error(&format!("broker socket did not carry over: {e}; pid {} counts as ended", r.pid))).ok();
            join(sock, r.pid, r.protocol, w)
        })
        .collect();
    let living = adopted.iter().any(|b| !b.is_gone());
    HOLDING.store(living, SeqCst);
    let now = Instant::now();
    *lock(&RENEWAL) = Some(Renewal { tried: 0, next: living.then_some(now), under_way: None, looked: now });
    adopted
}

/// Listens to a broker from now on, as the newest one.
fn join(sock: Option<UnixStream>, pid: i32, protocol: u32, w: &Wires) -> Arc<Broker> {
    let sock = sock.map(Arc::new);
    let (b, ps_tx) = Broker::over(sock.clone(), pid, protocol);
    if let Some(sock) = sock {
        // Weak: a reader must not count as holding its broker.
        let (from, w) = (Arc::downgrade(&b), w.clone());
        std::thread::spawn(move || {
            replies(sock, &from, ps_tx, &w);
            if let Some(b) = from.upgrade().filter(|b| !b.retired.load(SeqCst)) {
                b.ended(&w);
            }
        });
    }
    lock(&ALL).push(b.clone());
    b
}

/// The loop's turn after an Update: takes this build's broker in, starts a try that is due, lets older brokers go. True
/// when a new broker came in.
pub fn tick(w: &Wires) -> bool {
    let mut g = lock(&RENEWAL);
    let Some(r) = g.as_mut() else { return false };
    let mut renewed = false;
    let got = match r.under_way.as_ref().map(Receiver::try_recv) {
        None | Some(Err(TryRecvError::Empty)) => None,
        Some(Ok(got)) => Some(got),
        Some(Err(TryRecvError::Disconnected)) => Some(Err(std::io::Error::other("its try ended early"))),
    };
    if let Some(got) = got {
        r.under_way = None;
        match got {
            Ok((sock, pid)) => {
                let before = handle().map_or(0, |b| b.pid);
                join(Some(sock), pid, PROTOCOL, w);
                renewed = true;
                crate::log::info(&format!("broker pid {pid} of this build starts new panes and plugins; pid {before} keeps what it runs"));
            }
            Err(e) => {
                crate::log::warn(&format!("the broker of this build did not start: {e}; try {} of {TRIES}", r.tried));
                r.next = (r.tried < TRIES).then(|| Instant::now() + renew_every());
            }
        }
        HOLDING.store(false, SeqCst);
    }
    if r.next.is_some_and(|t| Instant::now() >= t) {
        r.next = None;
        if let Some(old) = handle().filter(|b| !b.is_gone()) {
            r.tried += 1;
            let (tx, rx) = channel();
            let bell = w.bell.clone();
            // Not started: `tx` goes with it, which reads as a try that ended.
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = tx.send(start_beside(&old));
                drop(old);
                bell.ring();
            });
            r.under_way = Some(rx);
        } else {
            HOLDING.store(false, SeqCst);
        }
    }
    if r.looked.elapsed() >= LOOK {
        r.looked = Instant::now();
        let_go();
    }
    renewed
}

/// Older brokers nothing needs any more end, and dead ones are forgotten.
fn let_go() {
    let leaving: Vec<Arc<Broker>> = {
        let mut all = lock(&ALL);
        let Some(now) = current(&all) else { return };
        let ours: Vec<i32> = all.iter().map(|b| b.pid).collect();
        all.extract_if(.., |b| may_leave(b, &now, &ours, crate::transport::children)).collect()
    };
    for b in leaving {
        if !b.is_gone() {
            b.retired.store(true, SeqCst);
            b.hang_up();
            crate::log::info(&format!("broker pid {} left: nothing of it runs", b.pid));
        }
        // The first one is this process's child, and stays a zombie until it is waited for.
        if b.pid > 0 {
            let pid = nix::unistd::Pid::from_raw(b.pid);
            std::thread::spawn(move || nix::sys::wait::waitpid(pid, None));
        }
    }
}

/// Whether `b` may end: `now`, the current broker, is another that has answered, only the list holds `b`, and its
/// children were read and are none but `ours`, the brokers. A program that ignores the hang-up outlives its pane, and
/// counts as inside one only while its broker lives.
fn may_leave(b: &Arc<Broker>, now: &Arc<Broker>, ours: &[i32], children: impl Fn(i32) -> Option<Vec<i32>>) -> bool {
    if Arc::ptr_eq(b, now) || Arc::strong_count(b) > 1 {
        return false;
    }
    b.is_gone() || now.answered.load(SeqCst) && b.pid != 0 && children(b.pid).is_some_and(|c| c.iter().all(|p| ours.contains(p)))
}

/// `Spawned` is the only message carrying a descriptor, so pairing it FIFO with the fd queue is exact.
fn replies(sock: Arc<UnixStream>, from: &Weak<Broker>, ps_tx: Sender<String>, w: &Wires) {
    let Wires { exits, notes, spawns, bell } = w;
    let mut rx = FdReader::new(sock);
    while let Some((rep, fd)) = rx.next() {
        let Some(b) = from.upgrade() else { return };
        b.answered.store(true, SeqCst);
        match rep {
            // A helper: its pane is this broker's to keep; once it ends, this broker forgets it.
            Rep::Spawned { id, pid } if id >= HELPER_IDS => helper_said(id, pid as i32, String::new()),
            Rep::Error { id, message } if id >= HELPER_IDS => helper_said(id, -1, format!("the older broker could not start it: {message}")),
            Rep::Exited { id, how } if id >= HELPER_IDS => {
                // Gone before it connected: stop waiting, and never accept whoever gets its pid next.
                helper_said(id, -1, format!("it ended first ({})", how.as_deref().unwrap_or("an older broker does not say how")));
                b.kill(id);
            }
            Rep::Spawned { id, pid } => {
                let got = fd.map(|fd| (Some(pid).filter(|p| *p != 0), fd)).ok_or_else(|| "master did not arrive".to_string());
                let _ = spawns.send((id, got));
                bell.ring();
            }
            Rep::Error { id, message } => {
                let _ = spawns.send((id, Err(message)));
                bell.ring();
            }
            Rep::Exited { id, how } => {
                let _ = exits.send((id, how));
                bell.ring();
            }
            Rep::Terminated { by } => {
                crate::log::warn_limited("broker signalled", &format!("a broker had SIGTERM from {by} and stays"));
                TERMINATED.store(true, SeqCst);
                bell.ring();
            }
            Rep::Ps { text } => {
                let _ = ps_tx.send(text);
            }
            Rep::Started { id, pid } => {
                crate::plugins::started(id, pid as i32);
                let _ = notes.send(ExecNote::Started { id, pid: pid as i32 });
                bell.ring();
            }
            Rep::ExecFailed { id, message } => {
                lock(&b.execs).retain(|x| *x != id);
                let _ = notes.send(ExecNote::Failed { id, message });
                bell.ring();
            }
            Rep::ExecExited { id, how } => {
                lock(&b.execs).retain(|x| *x != id);
                crate::plugins::exited(id);
                let _ = notes.send(ExecNote::Exited { id, how });
                bell.ring();
            }
        }
    }
}

impl Broker {
    /// Without a socket it is dead from the start, and one that ended before an Update is known at once, not when its
    /// reader comes to it. The sender is the reader's, for `ps`.
    fn over(sock: Option<Arc<UnixStream>>, pid: i32, protocol: u32) -> (Arc<Self>, Sender<String>) {
        let (ps_tx, ps_rx) = channel();
        let ended = |s: &Arc<UnixStream>| nix::sys::socket::recv(s.as_raw_fd(), &mut [0u8; 1], MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT) == Ok(0);
        let b = Broker {
            gone: AtomicBool::new(sock.as_ref().is_none_or(ended)),
            req: Mutex::new(sock),
            ps_reply: Mutex::new(ps_rx),
            pid,
            protocol,
            answered: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            execs: Mutex::new(Vec::new()),
        };
        (Arc::new(b), ps_tx)
    }

    pub fn is_gone(&self) -> bool {
        self.gone.load(SeqCst)
    }

    /// Its connection ended unasked.
    fn ended(&self, w: &Wires) {
        self.gone.store(true, SeqCst);
        let left = handle().filter(|b| !b.is_gone()).map_or("new panes cannot launch".into(), |b| format!("pid {} starts new panes", b.pid));
        crate::log::warn(&format!("broker pid {} ended: {left}", self.pid));
        for id in std::mem::take(&mut *lock(&self.execs)) {
            crate::plugins::exited(id);
            let _ = w.notes.send(ExecNote::Exited { id, how: Some(crate::plugins::BROKER_ENDED.into()) });
        }
        w.bell.ring();
    }

    /// It ends with its connection, and what it still runs with it.
    fn hang_up(&self) {
        if let Some(s) = lock(&self.req).as_ref() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn send(&self, req: &Req) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(req)?;
        line.push(b'\n');
        let sent = match lock(&self.req).as_deref() {
            Some(mut s) => s.write_all(&line),
            None => Err(std::io::ErrorKind::BrokenPipe.into()),
        };
        sent.map_err(|e| {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return e;
            }
            self.gone.store(true, SeqCst);
            std::io::Error::other(why_not())
        })
    }

    /// Returns once the request is written; the answer comes back as a `Spawned`.
    pub fn spawn(&self, id: usize, argv: &[String], cwd: &std::path::Path, cols: u16, rows: u16, env: Vec<(String, String)>) -> std::io::Result<()> {
        self.send(&Req::Spawn { id, argv: argv.to_vec(), cwd: cwd.to_path_buf(), cols, rows, env })
    }

    /// -1 for one whose socket did not carry over last time: the next build counts it as ended too.
    pub fn export_fd(&self) -> std::io::Result<RawFd> {
        let Some(fd) = lock(&self.req).as_ref().map(|s| s.as_raw_fd()) else { return Ok(-1) };
        nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()))?;
        Ok(fd)
    }

    pub fn resize(&self, id: usize, cols: u16, rows: u16) {
        let _ = self.send(&Req::Resize { id, cols, rows });
    }

    pub fn kill(&self, id: usize) {
        let _ = self.send(&Req::Kill { id });
    }

    /// Returns once the request is written; the answer comes back as an `ExecNote`.
    pub fn exec(&self, id: usize, argv: Vec<String>, env: Vec<(String, String)>, cwd: PathBuf) -> std::io::Result<()> {
        lock(&self.execs).push(id);
        self.send(&Req::Exec { id, argv, env, cwd })
    }

    pub fn stop_exec(&self, id: usize) {
        let _ = self.send(&Req::StopExec { id });
    }

    fn ps_via_broker(&self) -> Option<String> {
        let rx = lock(&self.ps_reply);
        // A table that came after its asker gave up is still fresh enough for this one.
        if let Some(late) = rx.try_iter().last() {
            return Some(late).filter(|t| !t.is_empty());
        }
        self.send(&Req::Ps).ok()?;
        rx.recv_timeout(REPLY_TIMEOUT).ok().filter(|t| !t.is_empty())
    }
}

/// `/bin/ps` is setuid and the sandbox forbids setuid programs, so it runs through the broker; without one (tests) it runs directly.
pub fn ps() -> Option<String> {
    if let Some(b) = handle() {
        return b.ps_via_broker();
    }
    ps_local()
}

fn ps_local() -> Option<String> {
    let out = crate::spawn::cmd("ps")
        .args(["-axww", "-o", "pid=,ppid=,pgid=,args="])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
pub fn ended_for_test() -> Arc<Broker> {
    Broker::over(None, 0, PROTOCOL).0
}

struct FdReader {
    sock: Arc<UnixStream>,
    buf: Vec<u8>,
    fds: std::collections::VecDeque<OwnedFd>,
}

impl FdReader {
    fn new(sock: Arc<UnixStream>) -> Self {
        Self { sock, buf: Vec::new(), fds: Default::default() }
    }

    fn next(&mut self) -> Option<(Rep, Option<OwnedFd>)> {
        loop {
            if let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                let Ok(rep) = serde_json::from_slice::<Rep>(&line[..line.len() - 1]) else {
                    continue;
                };
                let fd = matches!(rep, Rep::Spawned { .. }).then(|| self.fds.pop_front()).flatten();
                return Some((rep, fd));
            }
            let mut chunk = [0u8; 8192];
            let mut cmsg = nix::cmsg_space!(RawFd);
            let (bytes, got) = {
                let mut iov = [IoSliceMut::new(&mut chunk)];
                let msg = recvmsg::<()>(
                    self.sock.as_raw_fd(),
                    &mut iov,
                    Some(&mut cmsg),
                    MsgFlags::empty(),
                )
                .ok()?;
                let mut got: Vec<RawFd> = Vec::new();
                if let Ok(cmsgs) = msg.cmsgs() {
                    for c in cmsgs {
                        if let ControlMessageOwned::ScmRights(fds) = c {
                            got.extend(fds);
                        }
                    }
                }
                (msg.bytes, got)
            };
            for fd in got {
                self.fds.push_back(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            if bytes == 0 {
                return None;
            }
            self.buf.extend_from_slice(&chunk[..bytes]);
        }
    }
}

struct Child {
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

/// `nerd --broker`: internal, started by the daemon, or after an Update by the broker of an older build.
pub fn run() -> std::io::Result<()> {
    if let (Some(path), Ok(token)) = (std::env::var_os("NERD_BROKER_SOCK"), std::env::var("NERD_BROKER_TOKEN")) {
        let server = std::env::var("NERD_BROKER_SERVER").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        return serve(connect_back(&path, &token, server)?);
    }
    let fd: RawFd = std::env::var("NERD_BROKER_FD").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    // dup2 left it inheritable: a plugin holding it could speak for the broker to the daemon.
    nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC))?;
    serve(unsafe { UnixStream::from_raw_fd(fd) })
}

/// The helper's side of `start_beside`, in the hidden pane of an older broker.
fn connect_back(path: &std::ffi::OsStr, token: &str, server: i32) -> std::io::Result<UnixStream> {
    // SAFETY: no thread exists yet. Panes and plugins get this process's environment, and the token is not theirs.
    unsafe {
        std::env::remove_var("NERD_BROKER_SOCK");
        std::env::remove_var("NERD_BROKER_TOKEN");
        std::env::remove_var("NERD_BROKER_SERVER");
    }
    // Its terminal closes when the older broker goes, and it must outlive that; what it starts gets the default back.
    // SAFETY: setting a disposition installs no handler.
    unsafe { nix::sys::signal::signal(Signal::SIGHUP, nix::sys::signal::SigHandler::SigIgn) }.map_err(std::io::Error::from)?;
    let null = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null")?;
    for fd in 0..=2 {
        nix::unistd::dup2(null.as_raw_fd(), fd)?;
    }
    let mut sock = UnixStream::connect(path)?;
    // With NERD_SOCKET outside nerd's folder an isolated pane can put its own socket there, and would be obeyed.
    if server <= 0 || nix::sys::socket::getsockopt(&sock, nix::sys::socket::sockopt::LocalPeerPid) != Ok(server) {
        return Err(std::io::Error::other("another process holds the server's socket"));
    }
    sock.write_all(format!("{token}\n").as_bytes())?;
    Ok(sock)
}

static TERM_TO: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Signal-safe: one write, the sender's pid, to a pipe that never blocks.
extern "C" fn on_sigterm(_: i32, info: *mut nix::libc::siginfo_t, _: *mut nix::libc::c_void) {
    let errno = nix::errno::Errno::last_raw();
    // SAFETY: the kernel hands a valid siginfo to an SA_SIGINFO handler; the pid outlives the write.
    unsafe {
        let pid = if info.is_null() { 0 } else { (*info).si_pid() }.to_ne_bytes();
        nix::libc::write(TERM_TO.load(std::sync::atomic::Ordering::SeqCst), pid.as_ptr().cast(), pid.len());
    }
    nix::errno::Errno::set_raw(errno);
}

/// Force Quit of the terminal app the server came from sends SIGTERM to the broker, the shells and the agents. The broker
/// says so and stays: it ends with its server's connection. A handler, not SIG_IGN, which its children would inherit.
fn outlive_sigterm(out: Arc<Mutex<UnixStream>>) -> std::io::Result<()> {
    use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet};
    let (mut told, tell) = UnixStream::pair()?;
    tell.set_nonblocking(true)?;
    TERM_TO.store(std::os::fd::IntoRawFd::into_raw_fd(tell), std::sync::atomic::Ordering::SeqCst);
    let action = SigAction::new(SigHandler::SigAction(on_sigterm), SaFlags::SA_RESTART, SigSet::empty());
    // SAFETY: the handler makes one write and restores errno.
    unsafe { sigaction(Signal::SIGTERM, &action) }.map_err(std::io::Error::from)?;
    std::thread::spawn(move || {
        let mut pid = [0u8; 4];
        while std::io::Read::read_exact(&mut told, &mut pid).is_ok() {
            let pid = i32::from_ne_bytes(pid);
            reply(&out, &Rep::Terminated { by: format!("pid {pid} {}", crate::pty::comm(pid).unwrap_or_else(|| "gone".into())) }, None);
        }
    });
    Ok(())
}

fn serve(sock: UnixStream) -> std::io::Result<()> {
    let out = Arc::new(Mutex::new(sock.try_clone()?));
    outlive_sigterm(out.clone())?;
    let kids: Arc<Mutex<HashMap<usize, Child>>> = Arc::new(Mutex::new(HashMap::new()));
    // Plugin process groups by id; a group leader's pid is also its group id.
    let groups: Arc<Mutex<HashMap<usize, i32>>> = Arc::new(Mutex::new(HashMap::new()));
    let listing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Test aid, like NERD_PANIC_TEST: a broker slow to answer spawns.
    let delay = std::env::var("NERD_BROKER_DELAY_MS").ok().and_then(|s| s.parse().ok()).map(Duration::from_millis);

    let reader = BufReader::new(sock);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<Req>(&line) else { continue };
        match req {
            Req::Spawn { id, argv, cwd, cols, rows, env } => {
                if let Some(d) = delay {
                    std::thread::sleep(d);
                }
                match open_pane(id, &argv, &cwd, cols, rows, &env, &out) {
                    Ok((child, pid, master_fd)) => {
                        kids.lock().unwrap_or_else(|e| e.into_inner()).insert(id, child);
                        reply(&out, &Rep::Spawned { id, pid }, Some(master_fd));
                    }
                    Err(e) => reply(&out, &Rep::Error { id, message: e.to_string() }, None),
                }
            }
            Req::Resize { id, cols, rows } => {
                if let Some(c) = kids.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
                    let _ = c.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
                }
            }
            Req::Kill { id } => {
                let c = kids.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                if let Some(c) = c {
                    reap(c);
                }
            }
            // On a thread of its own: right after a login `ps` can hang for a minute, and panes and plugins must not wait
            // behind it. One at a time: whoever asks meanwhile takes the answer of the one that runs.
            Req::Ps => {
                if !listing.swap(true, SeqCst) {
                    let (out, running) = (out.clone(), listing.clone());
                    let started = std::thread::Builder::new().spawn(move || {
                        let text = ps_local().unwrap_or_default();
                        // Before the answer: who hears it may ask again at once.
                        running.store(false, SeqCst);
                        reply(&out, &Rep::Ps { text }, None);
                    });
                    if started.is_err() {
                        listing.store(false, SeqCst);
                    }
                }
            }
            Req::Exec { id, argv, env, cwd } => match exec(&argv, &env, &cwd) {
                Ok(mut child) => {
                    let pid = child.id() as i32;
                    groups.lock().unwrap_or_else(|e| e.into_inner()).insert(id, pid);
                    reply(&out, &Rep::Started { id, pid: pid as u32 }, None);
                    let (out, groups) = (out.clone(), groups.clone());
                    std::thread::spawn(move || {
                        let how = child.wait().ok().map(std_how);
                        // Whatever it left behind in its group goes with it.
                        let _ = killpg(pid, Signal::SIGKILL);
                        groups.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                        reply(&out, &Rep::ExecExited { id, how }, None);
                    });
                }
                Err(e) => reply(&out, &Rep::ExecFailed { id, message: e.to_string() }, None),
            },
            Req::StopExec { id } => {
                if let Some(pg) = groups.lock().unwrap_or_else(|e| e.into_inner()).get(&id).copied() {
                    std::thread::spawn(move || {
                        let _ = killpg(pg, Signal::SIGTERM);
                        std::thread::sleep(GRACE);
                        let _ = killpg(pg, Signal::SIGKILL);
                    });
                }
            }
        }
    }

    let pgs: Vec<i32> = groups.lock().unwrap_or_else(|e| e.into_inner()).values().copied().collect();
    for pg in &pgs {
        let _ = killpg(*pg, Signal::SIGTERM);
    }

    // The daemon dropped off; take the panes down with it or the shells are left with no owner.
    let all: Vec<Child> = kids.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, c)| c).collect();
    let n = all.len();
    for c in all {
        reap(c);
    }
    if n > 0 || !pgs.is_empty() {
        std::thread::sleep(GRACE + Duration::from_millis(50));
    }
    // The panes go with the broker, even one whose process has not ended yet.
    let left = std::mem::take(&mut *TEMPS.lock().unwrap_or_else(|e| e.into_inner()));
    for d in left {
        remove_temp(&d);
    }
    for pg in pgs {
        let _ = killpg(pg, Signal::SIGKILL);
    }
    Ok(())
}

fn killpg(pg: i32, sig: Signal) -> nix::Result<()> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pg), sig)
}

/// Its own session and process group, so a stop reaches everything it started.
fn exec(argv: &[String], env: &[(String, String)], cwd: &std::path::Path) -> std::io::Result<std::process::Child> {
    let Some(first) = argv.first() else {
        return Err(std::io::Error::other("empty command"));
    };
    let mut cmd = crate::spawn::cmd(first);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        use std::os::unix::process::CommandExt;
        // A broker beside an older one ignores SIGHUP; its plugins must not inherit that.
        cmd.pre_exec(|| {
            nix::sys::signal::signal(Signal::SIGHUP, nix::sys::signal::SigHandler::SigDfl).map_err(std::io::Error::from)?;
            nix::unistd::setsid().map(drop).map_err(std::io::Error::from)
        });
    }
    cmd.spawn()
}

/// Closing the master and the killer both send SIGHUP only: a broker in a hidden pane relies on ignoring it.
fn reap(c: Child) {
    drop(c.master);
    let mut killer = c.killer;
    std::thread::spawn(move || {
        std::thread::sleep(GRACE);
        let _ = killer.kill();
    });
}

type Opened = (Child, u32, RawFd);

fn open_pane(
    id: usize,
    argv: &[String],
    cwd: &std::path::Path,
    cols: u16,
    rows: u16,
    env: &[(String, String)],
    out: &Arc<Mutex<UnixStream>>,
) -> std::io::Result<Opened> {
    // An empty argv can arrive from an old snapshot; don't panic on it.
    let Some(first) = argv.first() else {
        return Err(std::io::Error::other("empty command"));
    };
    let sys = NativePtySystem::default();
    let pair = sys
        .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let mut cmd = CommandBuilder::new(first);
    for a in &argv[1..] {
        cmd.arg(a);
    }
    cmd.cwd(cwd);
    for (k, v) in env {
        cmd.env(k, v);
    }
    // Strip tmux/screen vars inherited from the client: Claude Code uses them to
    // route terminal queries through a tmux shim and would hang waiting for a reply.
    for k in ["TMUX", "TMUX_PANE", "STY", "WINDOW"] {
        cmd.env_remove(k);
    }
    let mut child = pair.slave.spawn_command(cmd).map_err(|e| std::io::Error::other(e.to_string()))?;
    let pid = child.process_id().unwrap_or(0);
    let temp = crate::isolation::own_temp(argv, env, pid);
    TEMPS.lock().unwrap_or_else(|e| e.into_inner()).extend(temp.clone());
    let killer = child.clone_killer();
    drop(pair.slave);

    let master_fd = pair
        .master
        .as_raw_fd()
        .ok_or_else(|| std::io::Error::other("master has no descriptor"))?;

    // EOF on the master won't come while a backgrounded job still holds the slave open
    // after the shell itself exits, so wait() on the process instead.
    let out = out.clone();
    std::thread::spawn(move || {
        let how = child.wait().ok().map(pty_how);
        if let Some(d) = temp {
            remove_temp(&d);
        }
        reply(&out, &Rep::Exited { id, how }, None);
    });

    Ok((Child { master: pair.master, killer }, pid, master_fd))
}

/// portable-pty keeps only strsignal's text, which on macOS ends in the number: "Killed: 9".
fn pty_how(s: portable_pty::ExitStatus) -> String {
    let sig = s.signal().map(|t| t.rsplit([' ', ':']).next().and_then(|n| n.parse().ok()).unwrap_or(0));
    exit_how(s.exit_code() as i32, sig)
}

fn std_how(s: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    exit_how(s.code().unwrap_or(-1), s.signal())
}

/// How a process left, worded the same for panes, plugins and the broker: `code N` or `signal N (SIGNAME)`.
fn exit_how(code: i32, signal: Option<i32>) -> String {
    match signal {
        Some(n) => format!("signal {n} ({})", Signal::try_from(n).map_or("unknown", |s| s.as_str())),
        None => format!("code {code}"),
    }
}

/// `fd` travels in SCM_RIGHTS on the same `sendmsg` as the line, so it's guaranteed to arrive no later.
fn reply(out: &Arc<Mutex<UnixStream>>, rep: &Rep, fd: Option<RawFd>) {
    let Ok(mut line) = serde_json::to_vec(rep) else { return };
    line.push(b'\n');
    let mut g = out.lock().unwrap_or_else(|e| e.into_inner());
    let raw = g.as_raw_fd();
    let fds = [fd.unwrap_or(-1)];
    let cmsgs: &[ControlMessage] =
        if fd.is_some() { &[ControlMessage::ScmRights(&fds)] } else { &[] };
    let sent = sendmsg::<()>(raw, &[IoSlice::new(&line)], cmsgs, MsgFlags::empty(), None);
    if let Ok(n) = sent
        && n < line.len()
    {
        let _ = g.write_all(&line[n..]);
    }
    let _ = g.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listener(name: &str) -> (std::os::unix::net::UnixListener, PathBuf) {
        let path = std::env::temp_dir().join(format!("nerd-xsock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        l.set_nonblocking(true).unwrap();
        (l, path)
    }

    /// Its other end, to be kept while it is to count as living.
    fn living(pid: i32) -> (Arc<Broker>, UnixStream) {
        let (mine, theirs) = UnixStream::pair().unwrap();
        (Broker::over(Some(Arc::new(mine)), pid, PROTOCOL).0, theirs)
    }

    #[test]
    fn the_newest_living_broker_is_the_current_one_else_the_newest_dead() {
        let ((a, _a), (b, _b), c) = (living(1), living(2), ended_for_test());
        let is = |all: &[&Arc<Broker>], want: &Arc<Broker>| Arc::ptr_eq(&current(&all.iter().map(|b| (*b).clone()).collect::<Vec<_>>()).unwrap(), want);
        assert!(is(&[&a, &b], &b), "the newest");
        assert!(is(&[&a, &b, &c], &b), "the newest that lives");
        b.gone.store(true, SeqCst);
        assert!(is(&[&a, &b, &c], &a), "an older one serves when the newer ones are gone");
        a.gone.store(true, SeqCst);
        assert!(is(&[&a, &b, &c], &c), "none lives: an Update still has one to hand over");
        assert!(current(&[]).is_none());

        let (mine, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        assert!(Broker::over(Some(Arc::new(mine)), 3, PROTOCOL).0.is_gone(), "one that ended before it was adopted");
    }

    #[test]
    fn a_place_in_the_handover_finds_its_broker_again() {
        let ((a, _a), (b, _b), (now, _n)) = (living(1), living(2), living(3));
        let older = [a.clone(), b.clone()];
        assert_eq!([Some(&a), Some(&b), Some(&now), None].map(|on| place(&older, on)), [Some(0), Some(1), None, None]);
        let adopted = [a.clone(), b.clone(), now.clone()];
        let back = [Some(0), Some(1), None, Some(7)].map(|at| placed(&adopted, at).unwrap().pid);
        assert_eq!(back, [1, 2, 3, 3], "none, or a place the file does not have, is the current one");
        assert!(placed(&[], None).is_none());
    }

    #[test]
    fn a_broker_leaves_only_when_nothing_at_all_needs_it() {
        let ((old, _o), (now, _n)) = (living(10), living(20));
        let ours = [10, 20];
        let kids = |k: &'static [i32]| move |_: i32| Some(k.to_vec());
        now.answered.store(true, SeqCst);
        assert!(may_leave(&old, &now, &ours, kids(&[])), "it runs nothing");
        assert!(may_leave(&old, &now, &ours, kids(&[20])), "only the broker that took over");

        assert!(!may_leave(&now, &now, &ours, kids(&[])), "the current one stays");
        now.answered.store(false, SeqCst);
        assert!(!may_leave(&old, &now, &ours, kids(&[])), "the current one has not shown it works");
        now.answered.store(true, SeqCst);
        let held = old.clone();
        assert!(!may_leave(&old, &now, &ours, kids(&[])), "a pane holds it");
        drop(held);
        let (nameless, _u) = living(0);
        assert!(!may_leave(&nameless, &now, &ours, kids(&[])), "its pid is not known, so neither are its children");
        assert!(!may_leave(&old, &now, &ours, |_| None), "its children could not be read");
        assert!(!may_leave(&old, &now, &ours, kids(&[20, 77])), "a program outlived its pane");
        assert!(may_leave(&old, &now, &ours, kids(&[])), "and each of these alone kept it");

        old.gone.store(true, SeqCst);
        let held = old.clone();
        assert!(!may_leave(&old, &now, &ours, |_| None), "a dead one is kept for whoever holds it");
        drop(held);
        assert!(may_leave(&old, &now, &ours, |_| None), "then forgotten, whatever became of its children");
        assert!(!may_leave(&old, &old, &ours, |_| None), "unless no other is left");
    }

    #[test]
    fn an_exit_says_its_code_or_signal() {
        assert_eq!(exit_how(3, None), "code 3");
        assert_eq!(exit_how(1, Some(9)), "signal 9 (SIGKILL)");
        let st = std::process::Command::new("/bin/sh").args(["-c", "exit 3"]).status().unwrap();
        assert_eq!(std_how(st), "code 3");
        let st = std::process::Command::new("/bin/sh").args(["-c", "kill -TERM $$"]).status().unwrap();
        assert_eq!(std_how(st), "signal 15 (SIGTERM)");
        assert_eq!(pty_how(st.into()), "signal 15 (SIGTERM)", "through portable-pty's strsignal text");
        assert_eq!(pty_how(portable_pty::ExitStatus::with_exit_code(0)), "code 0");
    }

    #[test]
    fn an_older_brokers_exit_parses_and_a_new_one_round_trips() {
        let old: Rep = serde_json::from_str(r#"{"Exited":{"id":3}}"#).unwrap();
        assert!(matches!(old, Rep::Exited { id: 3, how: None }));
        let old: Rep = serde_json::from_str(r#"{"ExecExited":{"id":4}}"#).unwrap();
        assert!(matches!(old, Rep::ExecExited { id: 4, how: None }));
        let line = serde_json::to_string(&Rep::Exited { id: 3, how: Some("code 1".into()) }).unwrap();
        assert!(matches!(serde_json::from_str(&line).unwrap(), Rep::Exited { id: 3, how: Some(h) } if h == "code 1"));
    }

    #[test]
    fn only_the_helpers_pid_with_the_token_becomes_a_broker() {
        let me = std::process::id() as i32;
        let soon = || Instant::now() + Duration::from_millis(600);

        // Another pid with the right token, as a plugin that read it would send.
        let (l, path) = listener("pid");
        let mut c = UnixStream::connect(&path).unwrap();
        c.write_all(b"tok\n").unwrap();
        assert!(accept_helper(&l, "tok", || me + 1, soon()).is_none(), "another pid is refused");

        // Another pid that stays silent is dropped unread, not waited on: reading it would add the token's full second
        // to a deadline of a tenth, so the bound between leaves room for a loaded machine's stall on both sides.
        let _silent = UnixStream::connect(&path).unwrap();
        let t = Instant::now();
        assert!(accept_helper(&l, "tok", || me + 1, Instant::now() + Duration::from_millis(100)).is_none());
        assert!(t.elapsed() < Duration::from_millis(700), "nothing was read from it: {:?}", t.elapsed());

        let mut c = UnixStream::connect(&path).unwrap();
        c.write_all(b"tok\n").unwrap();
        assert!(accept_helper(&l, "tok", || me, soon()).is_some(), "the helper's pid with the token");

        let mut c = UnixStream::connect(&path).unwrap();
        c.write_all(b"nope\n").unwrap();
        assert!(accept_helper(&l, "tok", || me, soon()).is_none(), "a wrong token is refused");

        // The old broker said it could not start the helper: no wait for the deadline.
        let t = Instant::now();
        assert!(accept_helper(&l, "tok", || -1, Instant::now() + Duration::from_secs(5)).is_none());
        assert!(t.elapsed() < Duration::from_secs(3), "it waited for the deadline: {:?}", t.elapsed());
        let _ = std::fs::remove_file(&path);
    }
}
