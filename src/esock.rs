//! The editor socket: an editor nerd started connects here at its start, and nerd sends it requests to open a file.
//! What comes back is read only as far as the fixed answer to nerd's own request.

use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::layout::PaneId;

/// The most an editor's message may hold, and how deep it may nest: anything past either closes the channel.
const FRAME: usize = 4096;
const DEPTH: usize = 8;
/// A message begun and not finished within this closes the channel.
const CUT: Duration = Duration::from_secs(2);
/// macOS's limit for a unix socket's path, its NUL included.
pub const SUN_PATH: usize = 104;

/// nvim: connects back for msgpack-RPC; a missing variable or socket leaves the editor as it was.
pub const NVIM_BOOT: &str = "lua local p = os.getenv('NERD_ESOCK'); if p and p ~= '' then pcall(vim.fn.sockconnect, 'pipe', p, {rpc = true}) end";
/// vim and vi: one line each, `.` and `execute` only, so `compatible` reads them too.
/// `s`: a selection opened it. The file the previous selection opened is wiped once another shows, while it is
/// unmodified, in no window and unchanged since (its `changedtick`); a file opened otherwise never is.
pub const VIM_FN: &str = r#"execute "function! NerdOpen(p, l, s)\nlet g:nerd_ro = 0\naugroup nerd_open_once\nautocmd!\nautocmd SwapExists * ++once let v:swapchoice = 'o' | let g:nerd_ro = 1\naugroup END\nlet r = 'done'\nlet last = bufnr('$')\ntry\nlet nb = bufadd(a:p)\nlet nw = win_findbuf(nb)\nif empty(nw) | execute 'silent hide buffer ' . nb | else | call win_gotoid(nw[0]) | endif\ncall setbufvar(nb, '&buflisted', 1)\nif a:l > 0 | call cursor(a:l, 1) | endif\ncatch\nlet r = 'error'\nfinally\nautocmd! nerd_open_once\nendtry\nif r ==# 'error' | return r | endif\nlet o = get(g:, 'nerd_sel', [0, 0])\nlet w = ''\nif o[0] > 0 && o[0] != nb && bufexists(o[0]) && !getbufvar(o[0], '&modified') && empty(win_findbuf(o[0])) && getbufvar(o[0], 'changedtick') == o[1]\nsilent! execute 'bwipeout ' . o[0]\nif !bufexists(o[0]) | let w = ' wiped' | endif\nendif\nlet g:nerd_sel = a:s && nb > last ? [nb, getbufvar(nb, 'changedtick')] : a:s && o[0] == nb ? o : [0, 0]\nreturn (g:nerd_ro ? 'readonly' : 'done') . w\nendfunction""#;
pub const VIM_BOOT: &str = "if has('channel') && !empty($NERD_ESOCK) | silent! let g:nerd_ch = ch_open('unix:' . $NERD_ESOCK, {'mode': 'json'}) | endif";
/// What nvim runs for each open: the file in the window showing it, else in the current one, listed as `:edit` lists
/// it, read-only when a swap file would ask; `bufadd` and `:buffer` leave 'wildignore' and the argument list alone.
/// The previous selection's file goes as in `VIM_FN`.
// ceiling: nvim fires no SwapExists for an RPC open, so its own swap named other than `.swp`, with the `.swp` beside it naming this file, stands for "a swap file exists"; the way past is nvim firing SwapExists for RPC opens.
const LUA: &str = "local p, l, s = ...
local ro = false
local last = vim.fn.bufnr('$')
local b
local g = vim.api.nvim_create_augroup('nerd_open_once', {clear = true})
vim.api.nvim_create_autocmd('SwapExists', {group = g, once = true, callback = function() vim.v.swapchoice = 'o'; ro = true end})
local ok = pcall(function()
  b = vim.fn.bufadd(p)
  local w = vim.fn.win_findbuf(b)
  if #w > 0 then vim.api.nvim_set_current_win(w[1]) else vim.cmd('silent hide buffer ' .. b) end
  vim.bo[b].buflisted = true
end)
pcall(vim.api.nvim_del_augroup_by_id, g)
if not ok then return 'error' end
local sw = vim.fn.swapname('%')
if not ro and sw ~= '' and not vim.endswith(sw, '.swp') and not vim.o.shortmess:find('A', 1, true) then
  local info = vim.fn.swapinfo((sw:gsub('%.s%a%a$', '.swp')))
  local here = vim.fn.resolve(vim.api.nvim_buf_get_name(0))
  local f = type(info.fname) == 'string' and info.fname or ''
  local mine
  if f:sub(1, 1) == '~' then mine = (f:gsub('^~[^/]*/', '~/')) == vim.fn.fnamemodify(here, ':~') else mine = f ~= '' and vim.fn.resolve(vim.fn.fnamemodify(f, ':p')) == here end
  if mine then vim.bo.readonly = true; ro = true end
end
if l then pcall(vim.api.nvim_win_set_cursor, 0, {l, 0}) end
local o = vim.g.nerd_sel or {0, 0}
local w = ''
if o[1] > 0 and o[1] ~= b and vim.api.nvim_buf_is_valid(o[1]) and not vim.bo[o[1]].modified and #vim.fn.win_findbuf(o[1]) == 0 and vim.api.nvim_buf_get_changedtick(o[1]) == o[2] then
  pcall(vim.api.nvim_buf_delete, o[1], {})
  if not vim.api.nvim_buf_is_valid(o[1]) then w = ' wiped' end
end
if s and b > last then vim.g.nerd_sel = {b, vim.api.nvim_buf_get_changedtick(b)} elseif not (s and o[1] == b) then vim.g.nerd_sel = {0, 0} end
return (ro and 'readonly' or 'done') .. w";

/// How an editor speaks on its channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// nvim's msgpack-RPC.
    Msgpack,
    /// vim's JSON channel.
    Json,
}

/// The answer to an open request: exactly one of the editor's fixed words, else an error. `true`: the file the
/// previous selection opened was wiped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    Done(bool),
    ReadOnly(bool),
    Error,
}

fn opened(word: &[u8]) -> Opened {
    match word {
        b"done" => Opened::Done(false),
        b"readonly" => Opened::ReadOnly(false),
        b"done wiped" => Opened::Done(true),
        b"readonly wiped" => Opened::ReadOnly(true),
        _ => Opened::Error,
    }
}

/// A connection the loop has to place.
pub struct Hello {
    pub stream: UnixStream,
    pub pid: i32,
    pub started: Option<u64>,
    pub accepted: u64,
    pub at: Instant,
    /// Counts it among the connections waiting for the loop until it is placed or closed.
    pub _slot: Slot,
}

/// Connections the loop has not placed yet, at most: past this one is closed at once, so no pane can fill the
/// server's descriptors through this socket.
const WAITING: usize = 16;

/// One of the `WAITING` places; given back when its connection is placed or closed.
#[derive(Default)]
pub struct Slot(Option<Arc<AtomicUsize>>);

impl Slot {
    fn take(count: &Arc<AtomicUsize>) -> Option<Slot> {
        if count.fetch_add(1, Ordering::SeqCst) >= WAITING {
            count.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot(Some(count.clone())))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(c) = &self.0 {
            c.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Only the owner may connect: an editor nerd started runs as the owner.
fn admitted(uid: Option<u32>, owner: u32) -> bool {
    uid == Some(owner)
}

/// What the socket's threads tell the loop.
pub enum Said {
    Hello(Hello),
    /// The answer to request `id` on connection `conn`.
    Reply { pane: PaneId, conn: u64, id: u32, result: Opened },
    /// The connection ended; `why` when the editor broke a rule.
    Gone { pane: PaneId, conn: u64, why: Option<String> },
}

/// Binds the editor socket, chmod 0600; refused when its path does not fit a unix socket.
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    if path.as_os_str().len() >= SUN_PATH {
        return Err(std::io::Error::other(format!("its path is {} bytes, {SUN_PATH} or more", path.as_os_str().len())));
    }
    crate::plugins::bind(path)
}

/// Hands every connection of the owner's to the loop, with its peer's pid, at most `WAITING` at a time; the loop decides.
pub fn listen(listener: UnixListener, said: Sender<Said>, bell: crate::bell::Bell) {
    std::thread::spawn(move || {
        let waiting = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(s) => s,
                Err(e) => {
                    // Out of descriptors, say: trying again at once would spin.
                    crate::log::warn_limited("editor socket accept", &format!("the editor socket could not accept: {e}"));
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let (at, accepted) = (Instant::now(), crate::msock::wall_micros());
            let uid = nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::LocalPeerCred).ok().map(|c| c.uid());
            if !admitted(uid, crate::policy::owner_uid()) {
                crate::log::warn_limited("editor socket stranger", &format!("refused an editor connection from uid {}", uid.map_or("unknown".into(), |u| u.to_string())));
                continue;
            }
            let Some(slot) = Slot::take(&waiting) else {
                crate::log::warn_limited("editor socket full", &format!("refused an editor connection: {WAITING} wait for the server already"));
                continue;
            };
            let Ok(pid) = nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::LocalPeerPid) else { continue };
            let started = crate::transport::start_time(pid);
            if said.send(Said::Hello(Hello { stream, pid, started, accepted, at, _slot: slot })).is_err() {
                return;
            }
            bell.ring();
        }
    });
}

/// The peer is the editor whose own process is `shell`: that process, or nvim's `--embed` server right below it; never deeper.
pub fn is_editor(peer: i32, shell: i32, nvim: bool, parent: impl Fn(i32) -> Option<i32>, exe: impl Fn(i32) -> Option<PathBuf>, argv: impl Fn(i32) -> Option<Vec<String>>) -> bool {
    peer == shell || (nvim && parent(peer) == Some(shell) && exe(peer).is_some_and(|e| exe(shell) == Some(e)) && argv(peer).is_some_and(|a| a.iter().any(|w| w == "--embed")))
}

/// A process's executable with links resolved, as the kernel knows it.
pub fn exe(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut buf = vec![0u8; nix::libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath writes at most the buffer's length.
    let n = unsafe { nix::libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..n as usize])))
}

static CONN: AtomicU64 = AtomicU64::new(1);

/// One editor's connection: requests go out through a writer thread, answers come back from a reader thread.
pub struct Channel {
    conn: u64,
    stream: UnixStream,
    tx: Sender<Vec<u8>>,
    wire: Wire,
    next: u32,
    stop: Arc<AtomicBool>,
    /// The copy handed to the next build: shutting the connection here would shut it there too.
    exported: Option<RawFd>,
    /// The request in flight and when it went.
    pub sent: Option<(u32, Instant)>,
}

impl Channel {
    pub fn open(stream: UnixStream, wire: Wire, next: u32, pane: PaneId, said: Sender<Said>, bell: crate::bell::Bell) -> std::io::Result<Channel> {
        let conn = CONN.fetch_add(1, Ordering::Relaxed);
        let (reader, mut writer) = (stream.try_clone()?, stream.try_clone()?);
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for bytes in rx {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let answer = |id, result| {
                let sent = said.send(Said::Reply { pane, conn, id, result }).is_ok();
                bell.ring();
                sent
            };
            let why = read(&reader, wire, &stopped, answer);
            if !stopped.load(Ordering::Relaxed) {
                let _ = said.send(Said::Gone { pane, conn, why });
                bell.ring();
            }
        });
        Ok(Channel { conn, stream, tx, wire, next: next.max(1), stop, exported: None, sent: None })
    }

    /// A channel the previous build handed over as `fd`.
    pub fn adopt(fd: RawFd, wire: Wire, next: u32, pane: PaneId, said: Sender<Said>, bell: crate::bell::Bell) -> std::io::Result<Channel> {
        nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC))?;
        // SAFETY: the handover names this descriptor for this pane alone.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        Channel::open(stream, wire, next, pane, said, bell)
    }

    pub fn conn(&self) -> u64 {
        self.conn
    }

    /// The id the next request takes.
    pub fn next(&self) -> u32 {
        self.next
    }

    /// Asks the editor to open `path`, at `line` when given; `selected`: a selection in the tree opened it.
    pub fn open_file(&mut self, path: &str, line: Option<u32>, selected: bool) {
        let id = self.next;
        self.next = self.next.checked_add(1).unwrap_or(1);
        let bytes = match self.wire {
            Wire::Msgpack => nvim_request(id, path, line, selected),
            Wire::Json => vim_request(id, path, line, selected),
        };
        let _ = self.tx.send(bytes);
        self.sent = Some((id, Instant::now()));
    }

    /// A copy of the connection that survives exec, for the next build.
    pub fn export_fd(&mut self) -> std::io::Result<RawFd> {
        let fd = nix::unistd::dup(self.stream.as_raw_fd())?;
        if let Err(e) = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty())) {
            let _ = nix::unistd::close(fd);
            return Err(e.into());
        }
        self.exported = Some(fd);
        Ok(fd)
    }

    /// The exec did not happen: the copy for the next build is closed and this build owns the connection again.
    pub fn unexport(&mut self) {
        if let Some(fd) = self.exported.take() {
            let _ = nix::unistd::close(fd);
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.exported.is_none() {
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// `["call", "NerdOpen", [path, line or 0, selected as 0 or 1], -id]`: vim answers `[-id, result]`.
fn vim_request(id: u32, path: &str, line: Option<u32>, selected: bool) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!(["call", "NerdOpen", [path, line.unwrap_or(0), u8::from(selected)], -i64::from(id)])).unwrap_or_default()
}

/// `[0, id, "nvim_exec_lua", [LUA, [path, line or nil, selected]]]` in msgpack, written by hand.
fn nvim_request(id: u32, path: &str, line: Option<u32>, selected: bool) -> Vec<u8> {
    let mut b = vec![0x94, 0x00, 0xce];
    b.extend(id.to_be_bytes());
    mp_str(&mut b, "nvim_exec_lua");
    b.push(0x92);
    mp_str(&mut b, LUA);
    b.push(0x93);
    mp_str(&mut b, path);
    match line {
        Some(n) => {
            b.push(0xce);
            b.extend(n.to_be_bytes());
        }
        None => b.push(0xc0),
    }
    b.push(if selected { 0xc3 } else { 0xc2 });
    b
}

fn mp_str(b: &mut Vec<u8>, s: &str) {
    let n = s.len();
    match n {
        0..32 => b.push(0xa0 | n as u8),
        32..256 => b.extend([0xd9, n as u8]),
        256..65536 => {
            b.push(0xda);
            b.extend((n as u16).to_be_bytes());
        }
        _ => {
            b.push(0xdb);
            b.extend((n as u32).to_be_bytes());
        }
    }
    b.extend_from_slice(s.as_bytes());
}

/// What the start of the bytes read holds.
#[derive(Debug, PartialEq)]
enum Frame {
    /// A whole message of this many bytes, and the answer in it when it is one.
    One(usize, Option<(u32, Opened)>),
    More,
    Bad(String),
}

/// Reads messages until the connection ends (None) or the editor breaks a rule (Some): a message is taken off the
/// socket only once whole, so one cut by an Update stays there for the next build.
fn read(s: &UnixStream, wire: Wire, stop: &AtomicBool, mut answer: impl FnMut(u32, Opened) -> bool) -> Option<String> {
    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = [0u8; FRAME];
    let mut cut: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let n = match nix::sys::socket::recv(s.as_raw_fd(), &mut buf, nix::sys::socket::MsgFlags::MSG_PEEK) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => continue,
            Err(_) => return None,
        };
        match frame(wire, &buf[..n]) {
            Frame::Bad(why) => return Some(why),
            Frame::More if n == FRAME => return Some(format!("a message over {FRAME} bytes")),
            Frame::More => {
                if cut.get_or_insert_with(Instant::now).elapsed() >= CUT {
                    return Some("a message left unfinished".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Frame::One(used, got) => {
                cut = None;
                if (&*s).read_exact(&mut buf[..used]).is_err() {
                    return None;
                }
                if let Some((id, result)) = got
                    && !answer(id, result)
                {
                    return None;
                }
            }
        }
    }
}

fn frame(wire: Wire, b: &[u8]) -> Frame {
    match wire {
        Wire::Json => json_frame(b),
        Wire::Msgpack => match mp(b, 0) {
            Err(why) => Frame::Bad(why),
            Ok(None) => Frame::More,
            Ok(Some((v, used))) => Frame::One(used, nvim_answer(&v)),
        },
    }
}

fn json_frame(b: &[u8]) -> Frame {
    let mut values = serde_json::Deserializer::from_slice(b).into_iter::<serde_json::Value>();
    match values.next() {
        None if b.is_empty() => Frame::More,
        None => Frame::One(b.len(), None),
        Some(Err(e)) if e.is_eof() => Frame::More,
        Some(Err(e)) => Frame::Bad(format!("not JSON: {e}")),
        Some(Ok(v)) if depth(&v) > DEPTH => Frame::Bad(format!("a message nested over {DEPTH} deep")),
        Some(Ok(v)) => Frame::One(values.byte_offset(), vim_answer(&v)),
    }
}

fn depth(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
        serde_json::Value::Object(o) => 1 + o.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// `[-id, result]`, the answer to a `call`; vim says "ERROR" when the call failed.
fn vim_answer(v: &serde_json::Value) -> Option<(u32, Opened)> {
    let [id, result] = v.as_array()?.as_slice() else { return None };
    let id = u32::try_from(id.as_i64()?.checked_neg()?).ok()?;
    Some((id, result.as_str().map_or(Opened::Error, |s| opened(s.as_bytes()))))
}

/// `[1, id, error, result]`, the answer to a request.
fn nvim_answer(v: &Mp) -> Option<(u32, Opened)> {
    let Mp::Arr(a) = v else { return None };
    let [Mp::Int(1), Mp::Int(id), error, result] = a.as_slice() else { return None };
    let id = u32::try_from(*id).ok()?;
    Some((id, match (error, result) {
        (Mp::Nil, Mp::Str(s)) => opened(s),
        _ => Opened::Error,
    }))
}

/// A msgpack value, kept only as far as an answer needs it.
#[derive(Debug, PartialEq)]
enum Mp<'a> {
    Nil,
    Int(i128),
    Str(&'a [u8]),
    Arr(Vec<Mp<'a>>),
    Other,
}

/// The value at the start of `b` and its length; None until it is all there. A length in a header is only compared
/// with the bytes at hand, never allocated.
fn mp(b: &[u8], depth: usize) -> Result<Option<(Mp<'_>, usize)>, String> {
    if depth > DEPTH {
        return Err(format!("a message nested over {DEPTH} deep"));
    }
    let Some(&t) = b.first() else { return Ok(None) };
    // The big-endian number in the `n` bytes after the type byte.
    let num = |n: usize| -> Option<u64> { Some(b.get(1..1 + n)?.iter().fold(0u64, |a, x| a << 8 | u64::from(*x))) };
    // `head` bytes then `len` more: skipped whole, or None until they arrived.
    let skip = |head: usize, len: Option<u64>| -> Option<usize> {
        let end = head.checked_add(usize::try_from(len?).ok()?)?;
        (b.len() >= end).then_some(end)
    };
    let fixed = |n: usize, v: Mp<'static>| Ok(skip(1, Some(n as u64)).map(|end| (v, end)));
    let int = |n: usize, signed: bool| {
        let Some(x) = num(n) else { return Ok(None) };
        let x = if signed { (i128::from(x) << (128 - 8 * n)) >> (128 - 8 * n) } else { i128::from(x) };
        Ok(Some((Mp::Int(x), 1 + n)))
    };
    let str_at = |head: usize, len: Option<u64>| Ok(skip(head, len).map(|end| (Mp::Str(&b[head..end]), end)));
    match t {
        0x00..=0x7f => Ok(Some((Mp::Int(i128::from(t)), 1))),
        0xe0..=0xff => Ok(Some((Mp::Int(i128::from(t as i8)), 1))),
        0xc0 => Ok(Some((Mp::Nil, 1))),
        0xc2 | 0xc3 => Ok(Some((Mp::Other, 1))),
        0xcc => int(1, false),
        0xcd => int(2, false),
        0xce => int(4, false),
        0xcf => int(8, false),
        0xd0 => int(1, true),
        0xd1 => int(2, true),
        0xd2 => int(4, true),
        0xd3 => int(8, true),
        0xca => fixed(4, Mp::Other),
        0xcb => fixed(8, Mp::Other),
        0xd4 => fixed(2, Mp::Other),
        0xd5 => fixed(3, Mp::Other),
        0xd6 => fixed(5, Mp::Other),
        0xd7 => fixed(9, Mp::Other),
        0xd8 => fixed(17, Mp::Other),
        0xa0..=0xbf => str_at(1, Some(u64::from(t & 0x1f))),
        0xd9 => str_at(2, num(1)),
        0xda => str_at(3, num(2)),
        0xdb => str_at(5, num(4)),
        0xc4 => Ok(skip(2, num(1)).map(|end| (Mp::Other, end))),
        0xc5 => Ok(skip(3, num(2)).map(|end| (Mp::Other, end))),
        0xc6 => Ok(skip(5, num(4)).map(|end| (Mp::Other, end))),
        0xc7 => Ok(skip(3, num(1)).map(|end| (Mp::Other, end))),
        0xc8 => Ok(skip(4, num(2)).map(|end| (Mp::Other, end))),
        0xc9 => Ok(skip(6, num(4)).map(|end| (Mp::Other, end))),
        0x90..=0x9f => items(b, 1, Some(u64::from(t & 0x0f)), 1, depth),
        0xdc => items(b, 3, num(2), 1, depth),
        0xdd => items(b, 5, num(4), 1, depth),
        0x80..=0x8f => items(b, 1, Some(u64::from(t & 0x0f)), 2, depth),
        0xde => items(b, 3, num(2), 2, depth),
        0xdf => items(b, 5, num(4), 2, depth),
        0xc1 => Err("not msgpack".into()),
    }
}

/// An array (`per` 1) or a map (`per` 2) of `count` entries after `head` bytes; a map is kept as Other.
fn items(b: &[u8], head: usize, count: Option<u64>, per: u64, depth: usize) -> Result<Option<(Mp<'_>, usize)>, String> {
    let Some(count) = count else { return Ok(None) };
    let mut at = head;
    let mut out = Vec::new();
    // Each entry takes a byte at least, so the bytes at hand bound the loop, whatever the header says.
    for _ in 0..count.saturating_mul(per) {
        if at >= b.len() {
            return Ok(None);
        }
        let Some((v, used)) = mp(&b[at..], depth + 1)? else { return Ok(None) };
        at += used;
        if per == 1 {
            out.push(v);
        }
    }
    Ok(Some((if per == 1 { Mp::Arr(out) } else { Mp::Other }, at)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_nvim_request_is_msgpack_with_the_path_as_one_string() {
        let path = format!("/d/{}", "x".repeat(300));
        let b = nvim_request(7, &path, Some(12), true);
        let Ok(Some((Mp::Arr(a), used))) = mp(&b, 0) else { panic!("not one value: {b:?}") };
        assert_eq!(used, b.len());
        assert_eq!(a[..3], [Mp::Int(0), Mp::Int(7), Mp::Str(b"nvim_exec_lua")]);
        let Mp::Arr(params) = &a[3] else { panic!("params") };
        assert_eq!(params[0], Mp::Str(LUA.as_bytes()));
        assert_eq!(params[1], Mp::Arr(vec![Mp::Str(path.as_bytes()), Mp::Int(12), Mp::Other]));
        assert_eq!(b.last(), Some(&0xc3), "true: a selection opened it");
        let b = nvim_request(1, "/a b", None, false);
        assert_eq!(b.last(), Some(&0xc2));
        let Ok(Some((Mp::Arr(a), _))) = mp(&b, 0) else { panic!("not one value") };
        assert_eq!(a[3], Mp::Arr(vec![Mp::Str(LUA.as_bytes()), Mp::Arr(vec![Mp::Str(b"/a b"), Mp::Nil, Mp::Other])]));
    }

    #[test]
    fn a_vim_request_is_a_call_with_a_negative_id() {
        let v: serde_json::Value = serde_json::from_slice(&vim_request(3, "/a \"b\"\\c", Some(4), false)).unwrap();
        assert_eq!(v, serde_json::json!(["call", "NerdOpen", ["/a \"b\"\\c", 4, 0], -3]));
        let v: serde_json::Value = serde_json::from_slice(&vim_request(3, "/a", None, true)).unwrap();
        assert_eq!(v, serde_json::json!(["call", "NerdOpen", ["/a", 0, 1], -3]));
        assert_eq!(vim_answer(&serde_json::json!([-3, "readonly"])), Some((3, Opened::ReadOnly(false))));
        assert_eq!(vim_answer(&serde_json::json!([-3, "done wiped"])), Some((3, Opened::Done(true))));
        assert_eq!(vim_answer(&serde_json::json!([-3, "ERROR"])), Some((3, Opened::Error)));
        assert_eq!(vim_answer(&serde_json::json!([-3, ["done"]])), Some((3, Opened::Error)));
        assert_eq!(vim_answer(&serde_json::json!([3, "done"])), None, "not an id nerd uses");
        assert_eq!(vim_answer(&serde_json::json!(["done"])), None);
    }

    #[test]
    fn only_an_exact_word_is_an_answer() {
        assert_eq!(opened(b"done"), Opened::Done(false));
        assert_eq!(opened(b"readonly"), Opened::ReadOnly(false));
        assert_eq!(opened(b"done wiped"), Opened::Done(true));
        assert_eq!(opened(b"readonly wiped"), Opened::ReadOnly(true));
        for w in [&b"Done"[..], b"done ", b"read-only", b"", b"error", b"wiped", b"done  wiped", b"done wiped ", b"error wiped"] {
            assert_eq!(opened(w), Opened::Error, "{w:?}");
        }
    }

    #[test]
    fn nvim_answers_are_read_and_everything_else_is_passed_over() {
        // [1, 9, nil, "done"]
        let done = [0x94, 0x01, 0x09, 0xc0, 0xa4, b'd', b'o', b'n', b'e'];
        assert_eq!(frame(Wire::Msgpack, &done), Frame::One(9, Some((9, Opened::Done(false)))));
        assert_eq!(frame(Wire::Msgpack, &done[..5]), Frame::More, "cut short");
        // [1, 9, [0, "boom"], nil]
        let failed = [0x94, 0x01, 0x09, 0x92, 0x00, 0xa4, b'b', b'o', b'o', b'm', 0xc0];
        assert_eq!(frame(Wire::Msgpack, &failed), Frame::One(11, Some((9, Opened::Error))));
        // [2, "nvim_buf_lines_event", {}]: a notification
        let mut note = vec![0x93, 0x02, 0xb4];
        note.extend(b"nvim_buf_lines_event");
        note.push(0x80);
        assert_eq!(frame(Wire::Msgpack, &note), Frame::One(note.len(), None));
        assert!(matches!(frame(Wire::Msgpack, &[0xc1]), Frame::Bad(_)));
    }

    #[test]
    fn a_header_that_claims_more_than_arrived_allocates_nothing_and_waits() {
        for b in [&[0xdd, 0xff, 0xff, 0xff, 0xff, 0x01][..], &[0xdb, 0xff, 0xff, 0xff, 0xff, b'a'], &[0xdf, 0xff, 0xff, 0xff, 0xff], &[0xc6, 0x7f, 0xff, 0xff, 0xff]] {
            assert_eq!(frame(Wire::Msgpack, b), Frame::More, "{b:?}");
        }
        let deep: Vec<u8> = std::iter::repeat_n(0x91, DEPTH + 1).chain([0x01]).collect();
        assert!(matches!(frame(Wire::Msgpack, &deep), Frame::Bad(w) if w.contains("nested")));
        let fine: Vec<u8> = std::iter::repeat_n(0x91, DEPTH).chain([0x01]).collect();
        assert_eq!(frame(Wire::Msgpack, &fine), Frame::One(DEPTH + 1, None));
    }

    #[test]
    fn json_messages_are_taken_one_at_a_time_within_their_limits() {
        assert_eq!(frame(Wire::Json, b"[-2,\"done\"][-3,"), Frame::One(11, Some((2, Opened::Done(false)))));
        assert_eq!(frame(Wire::Json, b"[-3,"), Frame::More);
        assert_eq!(frame(Wire::Json, b"  \n"), Frame::One(3, None));
        assert_eq!(frame(Wire::Json, b""), Frame::More);
        assert!(matches!(frame(Wire::Json, b"[-3,}"), Frame::Bad(_)));
        let deep = format!("{}1{}", "[".repeat(DEPTH + 1), "]".repeat(DEPTH + 1));
        assert!(matches!(frame(Wire::Json, deep.as_bytes()), Frame::Bad(w) if w.contains("nested")));
        let fine = format!("{}1{}", "[".repeat(DEPTH), "]".repeat(DEPTH));
        assert_eq!(frame(Wire::Json, fine.as_bytes()), Frame::One(fine.len(), None));
    }

    #[test]
    fn a_channel_closes_on_a_broken_rule_and_reads_answers_until_then() {
        let long: Vec<u8> = std::iter::once(b'"').chain(std::iter::repeat_n(b'a', FRAME)).collect();
        let done = vec![(1, Opened::Done(false))];
        for (wire, bytes, why, want) in [
            (Wire::Json, long, "over", vec![]),
            (Wire::Json, b"[-1,\"done\"] }".to_vec(), "not JSON", done.clone()),
            (Wire::Msgpack, vec![0x94, 0x01, 0x01, 0xc0, 0xa4, b'd', b'o', b'n', b'e', 0xc1], "not msgpack", done),
        ] {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            theirs.write_all(&bytes).unwrap();
            let mut got = Vec::new();
            let r = read(&ours, wire, &AtomicBool::new(false), |id, o| {
                got.push((id, o));
                true
            });
            assert!(r.as_deref().is_some_and(|w| w.contains(why)), "{wire:?}: {r:?}");
            assert_eq!(got, want, "{wire:?}: answers before the broken rule are read");
        }
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        assert_eq!(read(&ours, Wire::Json, &AtomicBool::new(false), |_, _| true), None, "the end of the connection");
    }

    #[test]
    fn only_the_owner_may_connect() {
        assert!(admitted(Some(501), 501));
        assert!(!admitted(Some(502), 501), "another account");
        assert!(!admitted(Some(0), 501), "not even root");
        assert!(!admitted(None, 501), "a peer whose uid cannot be read");
    }

    #[test]
    fn a_flood_of_connections_waits_sixteen_at_most_and_the_rest_are_closed_at_once() {
        let mut template = *b"/private/tmp/nerd-es-XXXXXX\0";
        // SAFETY: a NUL-terminated template that mkdtemp rewrites in place.
        assert!(!unsafe { nix::libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null());
        let dir = PathBuf::from(String::from_utf8_lossy(&template[..template.len() - 1]).into_owned());
        struct Removed(PathBuf);
        impl Drop for Removed {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _removed = Removed(dir.clone());
        let sock = dir.join("e.sock");
        let (tx, rx) = std::sync::mpsc::channel();
        listen(bind(&sock).unwrap(), tx, crate::bell::new().0);
        let peers: Vec<UnixStream> = (0..100).map(|_| UnixStream::connect(&sock).unwrap()).collect();
        let until = Instant::now() + Duration::from_secs(2);
        let mut closed = 0;
        for p in &peers {
            let _ = p.set_read_timeout(Some(until.saturating_duration_since(Instant::now()).max(Duration::from_millis(50))));
            if matches!((&*p).read(&mut [0u8; 1]), Ok(0)) {
                closed += 1;
            }
        }
        let waiting: Vec<Said> = rx.try_iter().collect();
        assert_eq!((waiting.len(), closed), (WAITING, 100 - WAITING), "the loop holds sixteen; the rest end at once");
        drop(waiting);
        let late = UnixStream::connect(&sock).unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5));
        assert!(matches!(got, Ok(Said::Hello(_))), "places are given back once the loop placed or closed them");
        drop((late, peers));
    }

    #[test]
    fn a_copy_made_for_an_update_that_did_not_happen_is_closed() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut c = Channel::open(ours, Wire::Json, 1, 1, tx, crate::bell::new().0).unwrap();
        let fd = c.export_fd().unwrap();
        assert!(nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFD).is_ok_and(|f| f & nix::libc::FD_CLOEXEC == 0), "kept open across exec");
        c.unexport();
        assert_eq!(nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFD), Err(nix::errno::Errno::EBADF), "closed");
        // Before the drop: macOS refuses the call with EINVAL once the other end is closed.
        theirs.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        drop(c);
        assert!(matches!(theirs.read(&mut [0u8; 1]), Ok(0)), "this build owns the connection again and closes it");
    }

    #[test]
    fn a_socket_path_too_long_for_macos_is_refused() {
        let long = PathBuf::from(format!("/private/tmp/{}", "x".repeat(SUN_PATH)));
        assert!(bind(&long).unwrap_err().to_string().contains("bytes"));
    }

    #[test]
    fn only_the_editor_or_nvims_embedded_server_right_below_it_is_its_editor() {
        let exe = |p: i32| Some(PathBuf::from(if p == 99 { "/bin/sh" } else { "/opt/homebrew/Cellar/neovim/bin/nvim" }));
        let argv = |p: i32| Some(if p == 20 { vec!["nvim".into(), "--embed".into()] } else { vec!["nvim".into()] });
        let parent = |p: i32| match p {
            20 | 21 | 99 => Some(10),
            30 => Some(20),
            _ => Some(1),
        };
        assert!(is_editor(10, 10, false, parent, exe, argv), "the editor itself");
        assert!(is_editor(10, 10, true, parent, exe, argv), "an nvim that runs in one process");
        assert!(is_editor(20, 10, true, parent, exe, argv), "nvim's --embed server");
        assert!(!is_editor(20, 10, false, parent, exe, argv), "vim has no embedded server");
        assert!(!is_editor(21, 10, true, parent, exe, argv), "a child of nvim's that is not its server");
        assert!(!is_editor(99, 10, true, parent, exe, |_| Some(vec!["sh".into(), "--embed".into()])), "another program saying --embed");
        assert!(!is_editor(30, 10, true, parent, exe, |_| Some(vec!["nvim".into(), "--embed".into()])), "a :terminal or :! below the server");
    }
}
