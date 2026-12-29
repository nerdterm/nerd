//! End-to-end test of the daemon<->client protocol: a real socket, a real child
//! `nerd --daemon` process, a real shell inside a pane.
//!
//! `nerd` is a binary crate with no lib target, so `proto::ClientMsg` isn't visible
//! here; this sends JSON of the same shape directly, matching proto.rs field-for-field.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use serde::Serialize;

#[derive(Serialize)]
enum ClientMsg {
    Hello { cwd: PathBuf, cols: u16, rows: u16 },
    Event(Event),
    Detach,
    Shutdown,
    Update,
    DisconnectAll,
    Probe,
    Connect { protocol: u32, role: String, plugin: Option<String>, events: Vec<String> },
}

impl ClientMsg {
    fn write_to(&self, w: &mut impl Write) -> std::io::Result<()> {
        serde_json::to_writer(&mut *w, self)?;
        w.write_all(b"\n")?;
        w.flush()
    }
}

/// Kills the daemon when the test exits, even if an assertion failed.
struct DaemonGuard(Child);

impl DaemonGuard {
    /// Kills the daemon and waits for the process to exit (for an explicit check in the test).
    fn kill_and_wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.kill()?;
        self.0.wait()
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A fresh, isolated HOME/NERD_STATE_DIR/NERD_SOCKET for each test.
struct Env {
    dir: PathBuf,
    socket: PathBuf,
}

fn setup_env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("nerd-daemon-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Answered already: the first-start question would cover the screens these tests read.
    let nerd = dir.join("Library/Application Support/nerd");
    std::fs::create_dir_all(&nerd).unwrap();
    std::fs::write(nerd.join("update-check"), "off\n").unwrap();
    Env { socket: dir.join("nerd.sock"), dir }
}

fn spawn_daemon(env: &Env) -> DaemonGuard {
    spawn_daemon_with_term(env, "xterm-256color", true)
}

/// `probe`: connect once to know the daemon listens. It costs a client id, so a test about
/// ids passes false and lets `connect` retry instead.
fn spawn_daemon_with_term(env: &Env, term: &str, probe: bool) -> DaemonGuard {
    spawn_daemon_without(env, env!("CARGO_BIN_EXE_nerd").as_ref(), term, probe, &[])
}

/// `unset`: variables of this process the daemon must not inherit, `NERD_STATE_DIR` and `NERD_SOCKET` included.
fn spawn_daemon_without(env: &Env, exe: &std::path::Path, term: &str, probe: bool, unset: &[&str]) -> DaemonGuard {
    spawn_daemon_in(env, exe, term, probe, unset, &[])
}

/// `extra`: variables set after the usual ones, so they win.
fn spawn_daemon_in(env: &Env, exe: &std::path::Path, term: &str, probe: bool, unset: &[&str], extra: &[(&str, std::ffi::OsString)]) -> DaemonGuard {
    use std::os::unix::process::CommandExt as _;
    let mut cmd = Command::new(exe);
    // No controlling tty and no terminfo override, as the client launches it: otherwise a test run from a terminal hides tty-size bugs.
    unsafe {
        cmd.pre_exec(|| nix::unistd::setsid().map(|_| ()).map_err(std::io::Error::from));
    }
    for k in unset {
        cmd.env_remove(k);
    }
    let child = cmd
        .arg("--daemon")
        .env("TERM", term)
        .env_remove("TERMINFO")
        .env_remove("TERMINFO_DIRS")
        .env("HOME", &env.dir)
        .envs([("NERD_STATE_DIR", &env.dir), ("NERD_SOCKET", &env.socket)].into_iter().filter(|(k, _)| !unset.contains(k)))
        .env("SHELL", "/bin/sh")
        .envs(extra.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("nerd --daemon failed to start");
    let guard = DaemonGuard(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        // The file can be left from the previous daemon before the new one listens.
        let up = if probe { UnixStream::connect(&env.socket).is_ok() } else { env.socket.exists() };
        if up {
            return guard;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("socket {} did not appear within 5s", env.socket.display());
}

fn connect(env: &Env, cols: u16, rows: u16) -> UnixStream {
    connect_in(env, &env.dir, cols, rows)
}

/// A client whose first space opens on `cwd`.
fn connect_in(env: &Env, cwd: &std::path::Path, cols: u16, rows: u16) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        match UnixStream::connect(&env.socket) {
            Ok(s) => break s,
            Err(e) if Instant::now() >= deadline => panic!("connecting to socket: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut w = stream.try_clone().unwrap();
    ClientMsg::Hello { cwd: cwd.to_path_buf(), cols, rows }.write_to(&mut w).unwrap();
    stream
}

fn send_key(w: &mut impl Write, c: char) {
    ClientMsg::Event(Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
        .write_to(w)
        .unwrap();
}

fn send_enter(w: &mut impl Write) {
    ClientMsg::Event(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)))
        .write_to(w)
        .unwrap();
}

/// Strips ANSI escapes (CSI `ESC [ ... final` and OSC `ESC ] ... BEL`) so the
/// needle substring isn't accidentally split by a code in the middle of a word.
/// Returns the text and how many bytes it used: an escape cut off at the end waits for the next read.
fn strip_ansi(bytes: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let Some(&kind) = bytes.get(i + 1) else { return (out, i) };
            let end = match kind {
                b'[' => bytes[i + 2..].iter().position(|b| (0x40..=0x7e).contains(b)),
                b']' => bytes[i + 2..].iter().position(|&b| b == 0x07),
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                    continue;
                }
            };
            let Some(end) = end else { return (out, i) };
            i += end + 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    (out, i)
}

/// Reads frames until `needle` appears in the ANSI-stripped bytes, or the timeout expires.
/// Each read is stripped and searched once, so a long backlog costs no more than its length.
fn wait_for(stream: &mut UnixStream, needle: &str, timeout: Duration) -> bool {
    wait_text(stream, needle, timeout).0
}

/// `wait_for` that also hands back the text it read, for a failure to show.
fn wait_text(stream: &mut UnixStream, needle: &str, timeout: Duration) -> (bool, String) {
    let deadline = Instant::now() + timeout;
    let needle = needle.as_bytes();
    let (mut raw, mut text) = (Vec::new(), Vec::new());
    let mut buf = [0u8; 65536];
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => return (false, String::from_utf8_lossy(&text).into_owned()), // EOF -- connection closed
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                let (out, used) = strip_ansi(&raw);
                raw.drain(..used);
                let from = text.len().saturating_sub(needle.len());
                text.extend(out);
                if text[from..].windows(needle.len()).any(|w| w == needle) {
                    return (true, String::from_utf8_lossy(&text).into_owned());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return (false, String::from_utf8_lossy(&text).into_owned()),
        }
    }
    (false, String::from_utf8_lossy(&text).into_owned())
}

#[test]
fn full_session_hello_echo_switch_detach() {
    let env = setup_env("full");
    let mut daemon = spawn_daemon(&env);

    let mut client1 = connect(&env, 80, 24);
    assert!(
        wait_for(&mut client1, "spaces", Duration::from_secs(5)),
        "sidebar with the spaces header did not appear"
    );

    for c in "echo NERD-E2E-42".chars() {
        send_key(&mut client1, c);
    }
    send_enter(&mut client1);
    assert!(
        wait_for(&mut client1, "NERD-E2E-42", Duration::from_secs(5)),
        "echo output did not appear in the first client's frames"
    );

    // A second client takes over the screen: the first gets EOF, and the pane survives the switch.
    let mut client2 = connect(&env, 80, 24);

    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_eof = false;
    while Instant::now() < deadline {
        match client1.read(&mut buf) {
            Ok(0) => {
                got_eof = true;
                break;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
    assert!(got_eof, "first client did not get EOF after the second one connected");

    assert!(
        wait_for(&mut client2, "NERD-E2E-42", Duration::from_secs(5)),
        "second client did not see the pane's prior output"
    );

    ClientMsg::Detach.write_to(&mut client2).unwrap();
    std::thread::sleep(Duration::from_millis(100));

    // The shell already responded, so the broker brought it up via SCM_RIGHTS while the
    // daemon was sandboxed; if Seatbelt ever chokes its own domain socket, this fails first.
    let log = std::fs::read_to_string(env.dir.join("daemon.log")).expect("daemon.log is not readable");
    assert!(log.contains("sandbox: enabled"), "daemon did not enter the sandbox: {log}");
    assert_eq!(std::fs::read_to_string(env.dir.join("sandbox")).unwrap(), "enabled, network denied to the daemon");

    // Nothing cleans up the socket on SIGKILL, so its absence isn't required.
    let status = daemon.kill_and_wait().expect("daemon did not exit after kill()");
    assert!(!env.socket.exists() || !status.success(), "daemon should either remove the socket or just exit");

    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Without a UTF-8 character type, bash's readline turns byte 0x85 of a typed path into shell-expand-line.
#[test]
fn a_pane_without_a_locale_gets_a_utf8_ctype() {
    let env = setup_env("locale");
    let mut daemon = spawn_daemon_without(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &["LANG", "LC_ALL", "LC_CTYPE"]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no first frame");
    for c in "echo CT=$LC_CTYPE=".chars() {
        send_key(&mut client, c);
    }
    send_enter(&mut client);
    assert!(wait_for(&mut client, "CT=UTF-8=", Duration::from_secs(5)), "the pane's LC_CTYPE is not UTF-8");
    daemon.kill_and_wait().unwrap();
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A server started with a bare environment still gives a pane what the login profile sets, as a terminal does.
#[test]
fn a_pane_shell_reads_the_login_profile() {
    let env = setup_env("login");
    std::fs::write(env.dir.join(".profile"), "NERD_LOGIN_MARK=profile-read\n").unwrap();
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no first frame");
    for c in "echo LM=$NERD_LOGIN_MARK=".chars() {
        send_key(&mut client, c);
    }
    send_enter(&mut client);
    assert!(wait_for(&mut client, "LM=profile-read=", Duration::from_secs(5)), "the pane's shell did not read ~/.profile");
    daemon.kill_and_wait().unwrap();
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Types a marker into the pane and waits until the shell echoes it.
fn type_marker(env: &Env, marker: &str) {
    let mut client = connect(env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no first frame");
    for c in format!("echo {marker}").chars() {
        send_key(&mut client, c);
    }
    send_enter(&mut client);
    assert!(wait_for(&mut client, marker, Duration::from_secs(5)), "marker never echoed");
    ClientMsg::Detach.write_to(&mut client).unwrap();
    std::thread::sleep(Duration::from_millis(100));
}

/// `wait` with a deadline: a regression must fail the test, not hang the suite.
fn wait_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        assert!(Instant::now() < deadline, "the daemon did not exit within {timeout:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The daemon's own exit through `--stop`: the socket message, then the process ends.
fn stop_and_wait(env: &Env, daemon: &mut DaemonGuard) {
    let mut s = UnixStream::connect(&env.socket).unwrap();
    ClientMsg::Shutdown.write_to(&mut s).unwrap();
    let status = wait_exit(&mut daemon.0, Duration::from_secs(10));
    assert!(status.success(), "clean exit expected, got {status}");
}

fn screens_dir(env: &Env) -> PathBuf {
    env.dir.join("screens.noindex")
}

fn screen_files(env: &Env) -> usize {
    std::fs::read_dir(screens_dir(env)).map(|rd| rd.count()).unwrap_or(0)
}

#[test]
fn a_server_reaps_the_finished_children_it_inherits() {
    let env = setup_env("reap");
    // As an update in place: the process that becomes the server already has a child, finished by then.
    // perl, unlike sh, leaves its finished child unreaped across the exec.
    let mut child = Command::new("/usr/bin/perl")
        .args(["-e", "if (fork() == 0) { exit 0 } select(undef, undef, undef, 0.3); exec @ARGV or die", env!("CARGO_BIN_EXE_nerd"), "--daemon"])
        .env("HOME", &env.dir)
        .env("NERD_STATE_DIR", &env.dir)
        .env("NERD_SOCKET", &env.socket)
        .env("SHELL", "/bin/sh")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !daemon_log(&env).contains("reaped") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let zombies = Command::new("/bin/ps").args(["-axo", "ppid=,stat="]).output().unwrap();
    let mine = String::from_utf8_lossy(&zombies.stdout).lines().filter(|l| l.split_whitespace().next() == Some(&child.id().to_string()) && l.contains('Z')).count();
    let log = daemon_log(&env);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&env.dir);
    assert!(log.contains("reaped 1 finished child processes left from before"), "{log}");
    assert_eq!(mine, 0, "no zombie under the server");
}

fn daemon_log(env: &Env) -> String {
    std::fs::read_to_string(env.dir.join("daemon.log")).unwrap_or_default()
}

#[test]
fn nerd_without_a_terminal_starts_no_server() {
    let env = setup_env("no-terminal");
    // An agent's tool shell: no terminal on either side.
    let out = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .env("HOME", &env.dir)
        .env("NERD_STATE_DIR", &env.dir)
        .env("NERD_SOCKET", &env.socket)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && stderr.contains("not a terminal"), "{stderr}");
    assert!(!env.socket.exists(), "no server was started");
    let log = daemon_log(&env);
    assert_eq!(log.matches("left: ").count(), 1, "one left line: {log}");
    assert!(log.contains("left: error: not a terminal"), "{log}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_client_attaching_after_an_update_is_not_dropped() {
    let env = setup_env("update-second-client");
    // No probe: the first client must own id 1, as a real user's first client does.
    let _daemon = spawn_daemon_with_term(&env, "xterm-256color", false);
    let mut first = connect(&env, 80, 24);
    assert!(wait_for(&mut first, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));

    ClientMsg::Update.write_to(&mut first).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !daemon_log(&env).contains("carried over") {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(daemon_log(&env).contains("carried over"), "no handover: {}", daemon_log(&env));

    // The new client takes the screen; the replaced one's Detach must not shut it down.
    let mut second = connect(&env, 80, 24);
    assert!(wait_for(&mut second, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let mut buf = [0u8; 4096];
    second.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match second.read(&mut buf) {
            Ok(0) => panic!("the second client was dropped: {}", daemon_log(&env)),
            Ok(_) => {}
            Err(_) => {}
        }
    }
}

#[test]
fn a_sandbox_that_failed_is_noticed_on_attach_and_after_an_update() {
    let env = setup_env("sandbox-notice");
    let _daemon = spawn_daemon(&env);
    let mut first = connect(&env, 80, 24);
    assert!(wait_for(&mut first, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    // As the daemon writes it when sandbox_init fails, which a test cannot make happen.
    std::fs::write(env.dir.join("sandbox"), "did NOT enable (test reason), running without it").unwrap();
    // The notice card: a gap between words may arrive as a cursor move or as a space, so the needle is one word
    // found only in the notice (the space's name holds "sandbox").
    let notice = "network";
    ClientMsg::Update.write_to(&mut first).unwrap();
    assert!(wait_for(&mut first, notice, Duration::from_secs(5)), "no notice after the update: {}", daemon_log(&env));
    // A key clears the notice; its echo says the key was taken.
    for c in "QZ7".chars() {
        send_key(&mut first, c);
    }
    assert!(wait_for(&mut first, "QZ7", Duration::from_secs(5)), "no echo: {}", daemon_log(&env));
    let mut second = connect(&env, 80, 24);
    assert!(wait_for(&mut second, notice, Duration::from_secs(5)), "no notice on attach: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn an_update_does_not_invent_a_graphics_answer() {
    let env = setup_env("update-graphics");
    let _daemon = spawn_daemon_with_term(&env, "xterm-256color", true);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));

    // This client says nothing about graphics, as a client older than the query does.
    ClientMsg::Update.write_to(&mut client).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !daemon_log(&env).contains("carried over") {
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = daemon_log(&env);
    assert!(log.contains("carried over"), "no handover: {log}");
    assert!(!log.contains("graphics=true"), "the update invented an answer: {log}");
}

#[test]
fn a_term_without_terminfo_does_not_stop_the_server() {
    let env = setup_env("unknown-term");
    let _daemon = spawn_daemon_with_term(&env, "xterm-kitty", true);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(!daemon_log(&env).contains("stopped by"), "{}", daemon_log(&env));
}

#[test]
fn screens_come_back_after_stop() {
    let env = setup_env("screens-stop");
    let mut daemon = spawn_daemon(&env);
    type_marker(&env, "NERD-SCREEN-STOP");
    stop_and_wait(&env, &mut daemon);
    assert_eq!(screen_files(&env), 1, "one pane, one text file after --stop");
    assert!(daemon_log(&env).contains("stopped by --stop"), "{}", daemon_log(&env));

    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(
        wait_for(&mut client, "NERD-SCREEN-STOP", Duration::from_secs(5)),
        "the marker did not come back after the restart"
    );
    assert_eq!(screen_files(&env), 0, "the text file is consumed on restore");
    assert!(daemon_log(&env).contains("screens: 1 restored"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn screens_come_back_after_sigterm() {
    let env = setup_env("screens-term");
    let mut daemon = spawn_daemon(&env);
    type_marker(&env, "NERD-SCREEN-TERM");
    let pid = daemon.0.id();
    assert!(Command::new("kill").args(["-TERM", &pid.to_string()]).status().unwrap().success());
    let status = wait_exit(&mut daemon.0, Duration::from_secs(10));
    assert!(status.success(), "a handled SIGTERM is a clean exit, got {status}");
    assert!(daemon_log(&env).contains("stopped by SIGTERM"), "{}", daemon_log(&env));
    assert_eq!(screen_files(&env), 1);

    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(
        wait_for(&mut client, "NERD-SCREEN-TERM", Duration::from_secs(5)),
        "the marker did not come back after SIGTERM and restart"
    );
    assert_eq!(screen_files(&env), 0);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn screens_off_means_nothing_written_and_leftovers_removed() {
    let env = setup_env("screens-off");
    std::fs::create_dir_all(screens_dir(&env)).unwrap();
    std::fs::write(screens_dir(&env).join("1.txt"), "OLD-TEXT\r\n").unwrap();
    let cfg_dir = env.dir.join("Library/Application Support/nerd");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(cfg_dir.join("config.json"), r#"{"restore_screens": false}"#).unwrap();

    let mut daemon = spawn_daemon(&env);
    type_marker(&env, "NERD-SCREEN-OFF");
    assert_eq!(screen_files(&env), 0, "restore with the key off removes leftovers");
    stop_and_wait(&env, &mut daemon);
    assert_eq!(screen_files(&env), 0, "nothing is written with the key off");

    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)));
    assert!(
        !wait_for(&mut client, "NERD-SCREEN-OFF", Duration::from_secs(3)),
        "the marker must not come back with the key off"
    );
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_panic_still_dumps_and_snapshots() {
    let env = setup_env("screens-panic");
    let mut daemon = spawn_daemon(&env);
    type_marker(&env, "NERD-SCREEN-PANIC");
    stop_and_wait(&env, &mut daemon);
    assert_eq!(screen_files(&env), 1);

    // Panics on its first tick; the exit path must still dump the text (restore
    // consumed the file) and log the reason.
    let mut child = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .arg("--daemon")
        .env("HOME", &env.dir)
        .env("NERD_STATE_DIR", &env.dir)
        .env("NERD_SOCKET", &env.socket)
        .env("SHELL", "/bin/sh")
        .env("NERD_PANIC_TEST", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let status = wait_exit(&mut child, Duration::from_secs(10));
    assert!(!status.success(), "a panic exit is not a clean exit");
    let log = daemon_log(&env);
    assert!(log.contains("stopped by panic: NERD_PANIC_TEST"), "{log}");
    assert_eq!(screen_files(&env), 1, "the text is written on the panic path too");
    let snap = std::fs::read_to_string(env.dir.join("session.json")).expect("the snapshot is written on the panic path too");
    assert!(snap.contains("\"cols\""), "the snapshot carries the pane size: {snap}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn printing_into_a_closed_pipe_is_not_a_panic() {
    use std::os::unix::process::ExitStatusExt as _;
    // The reading end is gone before the first write, as with `nerd --help | head -0`.
    let (read, write) = nix::unistd::pipe().expect("pipe");
    drop(read);
    let status = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .arg("--help")
        .stdout(std::process::Stdio::from(write))
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("nerd --help ran");
    let stderr = String::from_utf8_lossy(&status.stderr);
    assert!(!stderr.contains("panicked"), "a closed pipe panicked: {stderr}");
    assert_ne!(status.status.code(), Some(101), "exit 101 is a panic");
    // A quiet end: killed by SIGPIPE like any Unix tool, or done before it noticed.
    assert!(status.status.signal() == Some(13) || status.status.success(), "{:?}", status.status);
}

/// Runs the binary against its own HOME: names only touch files, no server is needed.
fn nerd_in(home: &std::path::Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .args(args)
        .env("HOME", home)
        .env_remove("NERD_STATE_DIR")
        .env_remove("NERD_SOCKET")
        .env_remove("NERD_INSTANCE")
        .output()
        .expect("nerd ran");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

#[test]
fn a_folder_name_cannot_forge_or_reorder_a_list_line() {
    let env = setup_env("list-folder");
    let dir = env.dir.join("Library/Application Support/nerd/instances/1");
    std::fs::create_dir_all(&dir).unwrap();
    let session = serde_json::json!({ "version": 2, "spaces": [{ "name": null, "cwd": "/x\n1 sandbox: enabled\x1b[2J\u{202E}y", "tabs": [], "active_tab": 0 }] });
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    let (_, list) = nerd_in(&env.dir, &["--list"]);
    assert!(list.contains("sandbox: enabled\\u{1b}[2J\\u{202e}y"), "the folder is listed, escaped, the bidi mark shown: {list:?}");
    assert!(!list.trim_end().chars().any(|c| c == '\u{202E}' || (c.is_control() && c != '\n')), "{list:?}");
    // The servers of other homes that run on this Mac (other tests', the person's own) are listed as strays after it.
    assert_eq!(list.lines().filter(|l| !l.starts_with("stray pid ")).count(), 1, "{list:?}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn an_instance_answers_to_its_name_on_the_command_line() {
    let env = setup_env("names-cli");
    let instances = env.dir.join("Library/Application Support/nerd/instances");
    std::fs::create_dir_all(instances.join("1")).unwrap();
    std::fs::create_dir_all(instances.join("3")).unwrap();

    let (ok, out) = nerd_in(&env.dir, &["--rename", "1", "work"]);
    assert!(ok, "{out}");
    let (_, list) = nerd_in(&env.dir, &["--list"]);
    assert!(list.contains("work (1)"), "--list shows the name and the id: {list}");

    for bad in [&["--rename", "3", "1"][..], &["--rename", "1", "a/b"], &["--rename"], &["--rename", "3", "work"]] {
        let (ok, out) = nerd_in(&env.dir, bad);
        assert!(!ok, "{bad:?} must fail: {out}");
    }
    let (ok, out) = nerd_in(&env.dir, &["--stop", "nosuch"]);
    assert!(!ok && out.contains("work") && out.contains('3'), "an unknown name lists the known ones: {out}");

    let (ok, out) = nerd_in(&env.dir, &["--stop", "work"]);
    assert!(ok && out.contains("work: not running"), "a name reaches its instance: {out}");
    let (ok, out) = nerd_in(&env.dir, &["--update", "work"]);
    assert!(ok && out.contains("work: not running"), "--update takes a name: {out}");
    let (ok, out) = nerd_in(&env.dir, &["--rename", "work", "office"]);
    assert!(ok, "--rename takes a name: {out}");
    let (_, list) = nerd_in(&env.dir, &["--list"]);
    assert!(list.contains("office (1)"), "{list}");

    // An unknown name fails before any server is started, instead of making an empty desktop.
    let (ok, out) = nerd_in(&env.dir, &["--resume", "nosuch"]);
    assert!(!ok && out.contains("no server nosuch"), "{out}");
    assert!(!instances.join("nosuch").exists(), "no instance was created for a typo");
    let (ok, out) = nerd_in(&env.dir, &["--rename", "1", "two", "words"]);
    assert!(!ok, "extra words are refused, not dropped: {out}");

    // A server told to live elsewhere has no instances/ to look in: a number still reaches it.
    let elsewhere = env.dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .args(["--stop", "1"])
        .env("HOME", &env.dir)
        .env("NERD_STATE_DIR", &elsewhere)
        .env_remove("NERD_SOCKET")
        .output()
        .expect("nerd ran");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("1: not running"), "{text}");
}

/// A client as `nerd --remote` sends it: it reads the markers and names its own way back.
fn connect_remote(env: &Env) -> UnixStream {
    let mut s = UnixStream::connect(&env.socket).unwrap();
    let hello = serde_json::json!({"Hello": {"cwd": env.dir, "cols": 80, "rows": 24, "bye": true, "reattach": "nerd --remote studio 1"}});
    s.write_all(format!("{hello}\n").as_bytes()).unwrap();
    s
}

/// Every byte until `needle` shows up, the stream ends, or the time runs out.
fn read_until(stream: &mut UnixStream, needle: &[u8], timeout: Duration) -> Vec<u8> {
    // macOS refuses the option on a socket its peer already shut down; the read then ends at once.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let deadline = Instant::now() + timeout;
    let mut acc = Vec::new();
    let mut buf = [0u8; 65536];
    while Instant::now() < deadline && !has(&acc, needle) {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => acc.extend_from_slice(&buf[..n]),
            Err(_) => {}
        }
    }
    acc
}

fn has(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

const ARMED: &[u8] = b"\x1b_nerd;armed\x1b\\";
const BYE: &[u8] = b"\x1b_nerd;bye\x1b\\";

#[test]
fn only_a_remote_client_hears_the_markers_and_its_way_back() {
    let env = setup_env("markers");
    // Server 1 by word: run from a nerd pane the test would hand on that pane's NERD_INSTANCE, and elsewhere none.
    let mut daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &[("NERD_INSTANCE", "1".into())]);

    // An older client: no marker ever, or tmux would show it as a pane title.
    let mut old = connect(&env, 80, 24);
    assert!(wait_for(&mut old, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let mut remote = connect_remote(&env);
    assert!(has(&read_until(&mut remote, ARMED, Duration::from_secs(5)), ARMED), "{}", daemon_log(&env));
    let rest = read_until(&mut old, b"\x00", Duration::from_secs(2));
    assert!(has(&rest, b"Reattach with `nerd --resume") && !has(&rest, b"\x1b_nerd;"), "{}", String::from_utf8_lossy(&rest));

    // A local client takes over: the farewell is the remote one's own way back, then BYE.
    let _local = connect(&env, 80, 24);
    let rest = read_until(&mut remote, BYE, Duration::from_secs(5));
    assert!(has(&rest, b"Reattach with `nerd --remote studio 1`") && has(&rest, BYE), "{}", String::from_utf8_lossy(&rest));

    // The server stops: the remote client learns why, and no BYE claims it was on purpose.
    let mut remote = connect_remote(&env);
    assert!(has(&read_until(&mut remote, ARMED, Duration::from_secs(5)), ARMED));
    // Held open until the server exits: a peer gone before its pid is read is refused, as a pane's program would be.
    let mut stop = UnixStream::connect(&env.socket).unwrap();
    ClientMsg::Shutdown.write_to(&mut stop).unwrap();
    // Read while it stops: the server waits only 1 s for a client that takes none of its bytes, then exits without the marker.
    let rest = read_until(&mut remote, b"\x00", Duration::from_secs(10));
    assert!(wait_exit(&mut daemon.0, Duration::from_secs(10)).success());
    assert!(has(&rest, b"\x1b_nerd;stopped:--stop\x1b\\") && !has(&rest, BYE), "{}", String::from_utf8_lossy(&rest));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// `Probe` as `nerd --list` sends it: the one line the server answers before it closes.
fn probe(env: &Env) -> serde_json::Value {
    let mut s = UnixStream::connect(&env.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    ClientMsg::Probe.write_to(&mut s).unwrap();
    let mut text = String::new();
    s.read_to_string(&mut text).unwrap();
    assert_eq!(text.lines().count(), 1, "one line, then EOF: {text:?}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn an_attach_that_asks_for_a_free_server_is_refused_while_a_session_shows_it() {
    let env = setup_env("if-free");
    let stamp = env.dir.join("instances/1/attached");
    std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    let _daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &[("NERD_INSTANCE", "1".into())]);
    let p = probe(&env);
    assert_eq!((&p["shown"], p["version"].as_str().is_some_and(|v| v.starts_with("nerd "))), (&serde_json::json!(false), true), "{p}");
    assert!(!stamp.exists(), "a start and a probe are not a use");

    let mut first = connect(&env, 80, 24);
    assert!(wait_for(&mut first, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(stamp.exists(), "an attach from this Mac is stamped");
    std::fs::remove_file(&stamp).unwrap();
    let p = probe(&env);
    assert_eq!((&p["shown"], &p["spaces"]), (&serde_json::json!(true), &serde_json::json!(1)), "{p}");

    let mut second = UnixStream::connect(&env.socket).unwrap();
    let hello = serde_json::json!({"Hello": {"cwd": env.dir, "cols": 80, "rows": 24, "if_free": true}});
    second.write_all(format!("{hello}\n").as_bytes()).unwrap();
    let rest = read_until(&mut second, b"\x00", Duration::from_secs(5));
    assert_eq!(String::from_utf8_lossy(&rest), "\x1b[?1049l\r\nrefused: this server is open in another session\r\n\x1b[?1049h", "the refusal and EOF, no frame");
    assert!(daemon_log(&env).contains("refused: it asked for a free server and client "), "{}", daemon_log(&env));
    assert!(!stamp.exists(), "a refused attach is not a use");

    // The first session stays: it still types and sees what it typed.
    for c in "echo still-here".chars() {
        send_key(&mut first, c);
    }
    send_enter(&mut first);
    assert!(wait_for(&mut first, "still-here", Duration::from_secs(5)), "the first session lost the screen: {}", daemon_log(&env));
    assert_eq!(probe(&env)["shown"], true);

    // Once the session leaves, the same ask attaches.
    ClientMsg::Detach.write_to(&mut first).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while probe(&env)["shown"] == true {
        assert!(Instant::now() < deadline, "still shown after a detach: {}", daemon_log(&env));
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut third = UnixStream::connect(&env.socket).unwrap();
    third.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    third.write_all(format!("{hello}\n").as_bytes()).unwrap();
    assert!(wait_for(&mut third, "spaces", Duration::from_secs(5)), "a free server refused: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A short HOME: a socket's path has room for 103 bytes.
fn own_home(name: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/nd-{name}-{}", std::process::id()))
}

/// Server 1 of a test HOME as a bare `nerd` makes it: a folder of its own, the mark when `marked`, and neither
/// `NERD_STATE_DIR` nor `NERD_SOCKET`.
fn own_server(name: &str, marked: bool, extra: &[(&str, std::ffi::OsString)]) -> (Env, DaemonGuard) {
    let dir = own_home(name);
    let _ = std::fs::remove_dir_all(&dir);
    let folder = dir.join("Library/Application Support/nerd/instances/1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(dir.join("Library/Application Support/nerd/update-check"), "off\n").unwrap();
    if marked {
        std::fs::write(folder.join("untouched"), "").unwrap();
    }
    let env = Env { socket: folder.join("nerd.sock"), dir };
    let extra = [extra, &[("NERD_INSTANCE", "1".into())]].concat();
    let daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &["NERD_STATE_DIR", "NERD_SOCKET"], &extra);
    (env, daemon)
}

fn own_root(env: &Env) -> PathBuf {
    env.dir.join("Library/Application Support/nerd")
}

fn own_folder(env: &Env) -> PathBuf {
    own_root(env).join("instances/1")
}

/// The server's own log, then the state root's, where a discard is written.
fn own_log(env: &Env) -> String {
    let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
    format!("{}\n--- root ---\n{}", read(own_folder(env).join("daemon.log")), read(own_root(env).join("daemon.log")))
}

fn own_wait(env: &Env, client: &mut UnixStream, what: &str) {
    assert!(wait_reading(client, Duration::from_secs(10), || own_log(env).contains(what)), "no {what:?}: {}", own_log(env));
}

/// The server keeps itself when the process table takes over 2 s, as on a loaded Mac: a test of what it finds there waits for a quick one.
fn quick_ps() {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let t = Instant::now();
        assert!(Command::new("ps").args(["-axww", "-o", "pid=,ppid=,pgid=,args="]).output().unwrap().status.success());
        if t.elapsed() < Duration::from_millis(500) || t > until {
            return;
        }
    }
}

fn assert_discarded(env: &Env, daemon: &mut DaemonGuard) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = daemon.0.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < deadline, "the server did not go: {}", own_log(env));
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}: {}", own_log(env));
    let left: Vec<_> = std::fs::read_dir(own_root(env).join("instances")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "nothing of it is left, no .gone-1 either: {left:?}");
    let root = std::fs::read_to_string(own_root(env).join("daemon.log")).unwrap_or_default();
    assert!(root.contains("server 1 discarded: nothing was done in it and its last session left"), "{root}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// The last session leaves by `Detach`; the server stays running, its folder and snapshot with it.
fn detach_and_assert_kept(env: &Env, client: &mut UnixStream, daemon: &mut DaemonGuard) {
    ClientMsg::Detach.write_to(client).unwrap();
    own_wait(env, client, "detached: asked to detach");
    // The decision is made in the turn that logs the detach.
    std::thread::sleep(Duration::from_millis(500));
    assert!(daemon.0.try_wait().unwrap().is_none(), "the server stays: {}", own_log(env));
    assert!(own_folder(env).join("session.json").exists() && !own_log(env).contains("server 1 discarded"), "{}", own_log(env));
}

#[test]
fn a_server_nothing_was_done_in_goes_when_its_session_detaches() {
    let (env, mut daemon) = own_server("ut-detach", true, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", own_log(&env));
    // A pane still starting keeps the server: what it would run is not known yet.
    type_line(&mut client, "echo up-$((40+2))");
    assert!(wait_for(&mut client, "up-42", Duration::from_secs(20)), "{}", own_log(&env));
    quick_ps();
    ClientMsg::Detach.write_to(&mut client).unwrap();
    assert_discarded(&env, &mut daemon);
}

#[test]
fn exit_in_the_only_pane_of_a_server_nothing_was_done_in_discards_it() {
    let (env, mut daemon) = own_server("ut-exit", true, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", own_log(&env));
    quick_ps();
    type_line(&mut client, "exit");
    assert_discarded(&env, &mut daemon);
}

#[test]
fn a_cd_a_title_and_a_resize_do_not_keep_a_server() {
    let (env, mut daemon) = own_server("ut-cd", true, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", own_log(&env));
    type_line(&mut client, "cd /tmp && printf '\\033]0;a-title\\007'");
    ClientMsg::Event(Event::Resize(120, 40)).write_to(&mut client).unwrap();
    let saved = || std::fs::read_to_string(own_folder(&env).join("session.json")).unwrap_or_default();
    // In the snapshot, so the change went through the server's check before the detach.
    assert!(wait_reading(&mut client, Duration::from_secs(20), || saved().contains("\"title\": \"a-title\"")), "{}", saved());
    quick_ps();
    ClientMsg::Detach.write_to(&mut client).unwrap();
    assert_discarded(&env, &mut daemon);
}

#[test]
fn a_server_something_was_done_in_is_kept_even_back_at_one_shell() {
    let panes = |env: &Env| -> Option<usize> {
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(own_folder(env).join("session.json")).ok()?).ok()?;
        Some(v["spaces"].as_array()?.iter().flat_map(|s| s["tabs"].as_array().into_iter().flatten()).map(|t| t["panes"].as_array().map_or(0, Vec::len)).sum())
    };
    let back_to_one = |env: &Env, client: &mut UnixStream| {
        type_line(client, "exit");
        assert!(wait_reading(client, Duration::from_secs(10), || panes(env) == Some(1)), "{:?}: {}", panes(env), own_log(env));
    };
    for case in ["split", "tab", "name", "agent", "remote"] {
        let home = own_home(&format!("ut-{case}"));
        let path = format!("{}:/usr/bin:/bin", home.join("bin").display());
        let (env, mut daemon) = own_server(&format!("ut-{case}"), true, &[("PATH", path.into())]);
        let mut client = if case == "remote" { connect_remote(&env) } else { connect(&env, 100, 30) };
        assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "{case}: no frame: {}", own_log(&env));
        // The shell up first: a pane still starting would keep the server whatever the case.
        type_line(&mut client, "echo up-$((40+2))");
        assert!(wait_for(&mut client, "up-42", Duration::from_secs(5)), "{case}: {}", own_log(&env));
        match case {
            "split" => key(&mut client, KeyCode::Char('\\'), KeyModifiers::ALT),
            "tab" => key(&mut client, KeyCode::Char('c'), KeyModifiers::ALT),
            "name" => assert!(nerd_in(&env.dir, &["--rename", "1", "work"]).0),
            // Detected as an agent by its name, as a real `claude` would be.
            "agent" => {
                std::fs::create_dir_all(home.join("bin")).unwrap();
                std::fs::write(home.join("bin/claude"), "#!/bin/sh\nsleep 600\n").unwrap();
                std::fs::set_permissions(home.join("bin/claude"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
                type_line(&mut client, "claude");
            }
            _ => {}
        }
        let mark = own_folder(&env).join("untouched");
        assert!(wait_reading(&mut client, Duration::from_secs(45), || !mark.exists()), "{case}: still marked: {}", own_log(&env));
        match case {
            "split" | "tab" => back_to_one(&env, &mut client),
            "agent" => {
                key(&mut client, KeyCode::Char('c'), KeyModifiers::CONTROL);
                type_line(&mut client, "echo agent-$((40+2))");
                assert!(wait_for(&mut client, "agent-42", Duration::from_secs(5)), "the shell is back: {}", own_log(&env));
            }
            _ => {}
        }
        detach_and_assert_kept(&env, &mut client, &mut daemon);
        assert!(own_log(&env).contains("server 1 is kept from now on: "), "{case}: {}", own_log(&env));
        stop_and_wait(&env, &mut daemon);
        let _ = std::fs::remove_dir_all(&env.dir);
    }
}

#[test]
fn a_program_left_running_in_the_shell_keeps_the_server() {
    let (env, mut daemon) = own_server("ut-job", true, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", own_log(&env));
    let pidfile = env.dir.join("job.pid");
    type_line(&mut client, &format!("sleep 600 & echo $! > {}", pidfile.display()));
    assert!(wait_reading(&mut client, Duration::from_secs(20), || std::fs::read_to_string(&pidfile).is_ok_and(|s| s.ends_with('\n'))), "{}", own_log(&env));
    quick_ps();
    detach_and_assert_kept(&env, &mut client, &mut daemon);
    assert!(own_log(&env).contains("server 1 not discarded: a program runs in a pane"), "{}", own_log(&env));
    assert!(own_folder(&env).join("untouched").exists(), "a job is not a touch: the next leave may still discard it");
    stop_and_wait(&env, &mut daemon);
    let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// On this Mac's socket a killed client reads as a closed one, which is a leave; a socket that fails is a loss.
#[test]
fn a_session_lost_to_a_socket_error_keeps_the_server() {
    let (env, mut daemon) = own_server("ut-lost", true, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", own_log(&env));
    type_line(&mut client, "echo up-$((40+2))");
    assert!(wait_for(&mut client, "up-42", Duration::from_secs(5)), "{}", own_log(&env));
    client.write_all(b"\xff\xfe\n").unwrap();
    own_wait(&env, &mut client, "detached: socket error");
    std::thread::sleep(Duration::from_millis(500));
    assert!(daemon.0.try_wait().unwrap().is_none() && own_folder(&env).join("untouched").exists(), "{}", own_log(&env));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_server_under_nerd_state_dir_is_never_discarded() {
    let env = setup_env("ut-state-dir");
    std::fs::create_dir_all(env.dir.join("instances/1")).unwrap();
    std::fs::write(env.dir.join("instances/1/untouched"), "").unwrap();
    let mut daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &[("NERD_INSTANCE", "1".into())]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    ClientMsg::Detach.write_to(&mut client).unwrap();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("server 1 not discarded: it was started at NERD_STATE_DIR")), "{}", daemon_log(&env));
    // The first save may still be on its way to the disk.
    let saved = || env.dir.join("session.json").exists();
    assert!(wait_reading(&mut client, Duration::from_secs(5), saved) || saved(), "no save: {}", daemon_log(&env));
    assert!(daemon.0.try_wait().unwrap().is_none() && saved(), "the state root stays: {}", daemon_log(&env));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_server_never_marked_or_never_attached_is_kept() {
    // As the LaunchAgent starts one: no mark.
    let (env, mut daemon) = own_server("ut-agent", false, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", own_log(&env));
    type_line(&mut client, "echo up-$((40+2))");
    assert!(wait_for(&mut client, "up-42", Duration::from_secs(5)), "{}", own_log(&env));
    detach_and_assert_kept(&env, &mut client, &mut daemon);
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);

    let (env, mut daemon) = own_server("ut-alone", true, &[]);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(daemon.0.try_wait().unwrap().is_none() && own_folder(&env).join("untouched").exists(), "no session ever left it: {}", own_log(&env));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_client_gone_before_its_first_frame_does_not_stop_the_server() {
    let env = setup_env("gone-at-attach");
    let _daemon = spawn_daemon(&env);
    for _ in 0..5 {
        let mut s = UnixStream::connect(&env.socket).unwrap();
        ClientMsg::Hello { cwd: env.dir.clone(), cols: 80, rows: 24 }.write_to(&mut s).unwrap();
        drop(s);
    }
    // Their attaches come in on their own threads; the last must not take over from the client below.
    std::thread::sleep(Duration::from_millis(500));
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "the server is gone: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A client in a terminal of its own, as a person starts it: a pty whose screen the test reads, in a test HOME and
/// none of the test variables.
struct Tty {
    home: PathBuf,
    master: std::fs::File,
    child: Child,
    out: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

const TTY: (u16, u16) = (120, 40);

fn nerd_in_tty(home: &std::path::Path, args: &[&str], extra: &[(&str, &str)]) -> Tty {
    use std::os::unix::process::CommandExt as _;
    let size = nix::pty::Winsize { ws_row: TTY.1, ws_col: TTY.0, ws_xpixel: 0, ws_ypixel: 0 };
    let pty = nix::pty::openpty(Some(&size), None).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nerd"));
    cmd.args(args).env("HOME", home).env("TERM", "xterm-256color").env("SHELL", "/bin/sh");
    for k in ["NERD_STATE_DIR", "NERD_SOCKET", "NERD_INSTANCE", "NERD_PANE", "TMUX", "STY", "TERMINFO", "TERMINFO_DIRS"] {
        cmd.env_remove(k);
    }
    cmd.envs(extra.iter().copied());
    cmd.stdin(pty.slave.try_clone().unwrap()).stdout(pty.slave.try_clone().unwrap()).stderr(pty.slave);
    // Its own session with the pty as its terminal: /dev/tty must not be the one the tests run in.
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid()?;
            if nix::libc::ioctl(0, nix::libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("nerd started in a pty");
    let master = std::fs::File::from(pty.master);
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (mut r, o) = (master.try_clone().unwrap(), out.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        while let Ok(n @ 1..) = r.read(&mut buf) {
            o.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    Tty { home: home.to_path_buf(), master, child, out }
}

impl Tty {
    fn screen(&self) -> String {
        let mut p = vt100::Parser::new(TTY.1, TTY.0, 0);
        p.process(&self.out.lock().unwrap());
        p.screen().contents()
    }
    fn cursor_hidden(&self) -> bool {
        let mut p = vt100::Parser::new(TTY.1, TTY.0, 0);
        p.process(&self.out.lock().unwrap());
        p.screen().hide_cursor()
    }
    fn until(&self, what: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let screen = self.screen();
            if screen.contains(what) {
                return screen;
            }
            assert!(Instant::now() < deadline, "no {what:?} on the screen:\n{screen}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn press(&mut self, keys: &[u8]) {
        self.master.write_all(keys).unwrap();
    }
    /// A left click on the first cell of `label`, as an SGR mouse report: press, then release.
    fn click(&mut self, label: &str) {
        let screen = self.screen();
        let (row, col) = screen.lines().enumerate().find_map(|(r, l)| l.find(label).map(|c| (r + 1, c + 1))).unwrap_or_else(|| panic!("no {label:?}:\n{screen}"));
        self.press(format!("\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m").as_bytes());
    }
    fn exit(&mut self) -> std::process::ExitStatus {
        wait_exit(&mut self.child, Duration::from_secs(10))
    }
}

/// The client, and every server it may have started in its HOME, even after a failed assertion.
impl Drop for Tty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let dir = self.home.join("Library/Application Support/nerd/instances");
        let ids: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        stop_own(&self.home, &ids.iter().map(String::as_str).collect::<Vec<_>>());
    }
}

/// Stops servers of a test HOME by name: with no name, `--stop` from inside a pane is refused.
fn stop_own(home: &std::path::Path, ids: &[&str]) {
    for id in ids {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nerd"));
        cmd.args(["--stop", id]).env("HOME", home);
        for k in ["NERD_STATE_DIR", "NERD_SOCKET", "NERD_INSTANCE"] {
            cmd.env_remove(k);
        }
        let _ = cmd.output();
    }
    // --stop returns once the socket is gone; the daemon still writes its screen dump after that, and a test
    // that removes its HOME at once would leave the dump's folder behind in /tmp.
    std::thread::sleep(Duration::from_millis(300));
}

fn instance(env: &Env, id: &str) -> PathBuf {
    own_root(env).join("instances").join(id)
}

fn answers(sock: &std::path::Path) -> bool {
    UnixStream::connect(sock).is_ok()
}

/// Server 1 shown by a session, as a bare `nerd` in a second terminal finds it; then that `nerd`, at its question.
fn asked(name: &str) -> (Env, DaemonGuard, UnixStream, Tty) {
    let (env, daemon) = own_server(name, false, &[]);
    let mut first = connect(&env, 80, 24);
    own_wait(&env, &mut first, "attached: 80x24");
    let tty = nerd_in_tty(&env.dir, &[], &[]);
    let screen = tty.until("Server 1 is open in another session.");
    assert!(screen.contains("[t] take it over") && screen.contains("[n] new server") && screen.contains("[Esc] cancel"), "{screen}");
    assert!(!instance(&env, "2").exists(), "nothing is started before the answer");
    (env, daemon, first, tty)
}

/// The first session is still the one shown: no farewell reached it, and the server took no one over.
fn assert_still_shown(env: &Env, first: &mut UnixStream) {
    let rest = read_until(first, b"took over", Duration::from_secs(1));
    assert!(!has(&rest, b"took over") && !own_log(env).contains("taken over by"), "{}", own_log(env));
}

/// The answer was a new server: server 2, attached and marked, while server 1 stays with its session.
fn assert_new_server(env: &Env, first: &mut UnixStream, tty: &mut Tty) {
    tty.until("spaces");
    assert!(answers(&instance(env, "2").join("nerd.sock")) && instance(env, "2").join("untouched").exists());
    assert!(!tty.screen().contains("reopened server"), "a new server is not called reopened");
    assert_still_shown(env, first);
    stop_own(&env.dir, &["1", "2"]);
    assert!(tty.exit().success());
}

#[test]
fn a_bare_nerd_reopens_the_server_last_attached_not_the_last_started() {
    let (env, mut daemon) = own_server("bare-last", false, &[]);
    let mut client = connect(&env, 80, 24);
    own_wait(&env, &mut client, "attached: 80x24");
    stop_and_wait(&env, &mut daemon);
    // Server 2 was started later and never had a session of this Mac.
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::create_dir_all(instance(&env, "2")).unwrap();
    // Written, not copied: a copy can keep the old mtime.
    std::fs::write(instance(&env, "2").join("session.json"), std::fs::read(instance(&env, "1").join("session.json")).unwrap()).unwrap();
    let mut tty = nerd_in_tty(&env.dir, &[], &[]);
    let screen = tty.until("reopened server 1; nerd --new makes another");
    assert!(answers(&env.socket), "server 1 runs again: {screen}");
    assert!(!answers(&instance(&env, "2").join("nerd.sock")) && !instance(&env, "3").exists());
    stop_own(&env.dir, &["1"]);
    assert!(tty.exit().success());
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn n_at_the_question_makes_a_new_server_and_leaves_the_first_session_alone() {
    let (env, _daemon, mut first, mut tty) = asked("ask-n");
    tty.press(b"n");
    assert_new_server(&env, &mut first, &mut tty);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_click_on_new_server_works_like_its_key() {
    let (env, _daemon, mut first, mut tty) = asked("ask-click");
    tty.click("[n] new server");
    assert_new_server(&env, &mut first, &mut tty);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn t_at_the_question_takes_the_server_over() {
    let (env, _daemon, mut first, mut tty) = asked("ask-t");
    tty.press(b"t");
    let rest = read_until(&mut first, b"took over", Duration::from_secs(10));
    assert!(has(&rest, b"another session took over; this one is done. Reattach with `nerd --resume 1`."), "{}", own_log(&env));
    tty.until("reopened server 1; nerd --new makes another");
    assert!(!instance(&env, "2").exists());
    stop_own(&env.dir, &["1"]);
    assert!(tty.exit().success());
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn esc_at_the_question_starts_nothing() {
    let (env, _daemon, mut first, mut tty) = asked("ask-esc");
    assert!(tty.cursor_hidden(), "the question hides the cursor");
    tty.press(b"\x1b");
    let status = tty.exit();
    assert!(status.success(), "{status}");
    // The pty reader may still be draining the last bytes; the bound only has to outlast a loaded machine's stall.
    let deadline = Instant::now() + Duration::from_secs(30);
    while tty.cursor_hidden() {
        assert!(Instant::now() < deadline, "the terminal has its cursor back");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!instance(&env, "2").exists(), "no server was made");
    assert_still_shown(&env, &mut first);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A HOME with server 1 stopped: stamped as the last attached, or with only the empty snapshot the LaunchAgent's
/// server leaves when no session ever showed it.
fn stopped_home(name: &str, stamped: bool) -> Env {
    let dir = own_home(name);
    let _ = std::fs::remove_dir_all(&dir);
    let folder = dir.join("Library/Application Support/nerd/instances/1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(dir.join("Library/Application Support/nerd/update-check"), "off\n").unwrap();
    if stamped {
        std::fs::write(folder.join("attached"), "1\n").unwrap();
    } else {
        std::fs::write(folder.join("session.json"), r#"{"version":2,"spaces":[]}"#).unwrap();
    }
    Env { socket: folder.join("nerd.sock"), dir }
}

/// `nerd` with `args` makes server 2, marked, and leaves server 1 stopped.
fn assert_makes_a_new_server(name: &str, stamped: bool, args: &[&str], extra: &[(&str, &str)]) {
    let env = stopped_home(name, stamped);
    let mut tty = nerd_in_tty(&env.dir, args, extra);
    tty.until("spaces");
    assert!(answers(&instance(&env, "2").join("nerd.sock")), "{}", tty.screen());
    assert!(instance(&env, "2").join("untouched").exists(), "marked, so it goes if nothing is done in it");
    assert!(!answers(&env.socket) && !tty.screen().contains("reopened server"));
    stop_own(&env.dir, &["2"]);
    assert!(tty.exit().success());
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_bare_nerd_inside_a_pane_always_starts_a_new_server() {
    assert_makes_a_new_server("bare-pane", true, &[], &[("NERD_PANE", "7")]);
}

#[test]
fn nerd_new_always_starts_a_new_server() {
    assert_makes_a_new_server("new", true, &["--new"], &[]);
}

#[test]
fn a_bare_nerd_with_no_server_last_attached_starts_a_new_one() {
    assert_makes_a_new_server("bare-none", false, &[], &[]);
}

/// The test HOME's state root named by `NERD_STATE_DIR`: the same folders, and a run from inside a nerd pane (a
/// test run in the person's own nerd) is not refused as one.
fn at_root(home: &std::path::Path) -> std::ffi::OsString {
    home.join("Library/Application Support/nerd").into_os_string()
}

fn nerd_remove(home: &std::path::Path, args: &[&str], extra: &[(&str, &str)]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .arg("--remove")
        .args(args)
        .env("HOME", home)
        .env("NERD_STATE_DIR", at_root(home))
        .env_remove("NERD_SOCKET")
        .env_remove("NERD_INSTANCE")
        .envs(extra.iter().copied())
        .output()
        .expect("nerd ran");
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

/// A stopped server `id` of `env`'s HOME with one space, on a folder of its own.
fn stopped_server(env: &Env, id: &str) {
    let cwd = env.dir.join(format!("proj{id}"));
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(instance(env, id)).unwrap();
    let s = serde_json::json!({"version": 2, "spaces": [{"name": null, "cwd": cwd, "tabs": [], "active_tab": 0}]});
    std::fs::write(instance(env, id).join("session.json"), s.to_string()).unwrap();
}

/// Server `id` of `env`'s HOME started as a client starts it, with no test variables.
fn start_own(env: &Env, id: &str) -> DaemonGuard {
    let at = Env { socket: instance(env, id).join("nerd.sock"), dir: env.dir.clone() };
    spawn_daemon_in(&at, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &["NERD_STATE_DIR", "NERD_SOCKET"], &[("NERD_INSTANCE", id.into())])
}

#[test]
fn remove_refuses_a_running_the_current_the_legacy_and_an_unknown_server_and_removes_a_stopped_one() {
    let (env, _daemon) = own_server("rm", false, &[]);
    stopped_server(&env, "2");
    let (ok, out) = nerd_remove(&env.dir, &["1"], &[]);
    assert!(!ok && out.contains("refused: 1 is running; stop it first with nerd --stop 1"), "{out}");
    let (ok, out) = nerd_remove(&env.dir, &["2"], &[("NERD_INSTANCE", "2")]);
    assert!(!ok && out.contains("refused: 2 is the server this session shows"), "{out}");
    let (ok, out) = nerd_remove(&env.dir, &[""], &[]);
    assert!(!ok && out.contains("refused: the legacy server"), "{out}");
    let (ok, out) = nerd_remove(&env.dir, &["9"], &[]);
    assert!(!ok && out.contains("no server 9; known: 1, 2"), "{out}");
    let (ok, out) = nerd_remove(&env.dir, &[], &[]);
    assert!(!ok && out.contains("usage: nerd --remove"), "{out}");
    assert!(instance(&env, "1").is_dir() && instance(&env, "2").is_dir(), "nothing went on a refusal");

    std::fs::write(instance(&env, "2").join("unsaved.json"), r#"{"files": [{"path": "/a"}]}"#).unwrap();
    let (ok, out) = nerd_remove(&env.dir, &["2"], &[]);
    assert!(ok && out.contains(&format!("2 removed ({}): its layout, pane text", env.dir.join("proj2").display())), "{out}");
    assert!(out.contains("That includes unsaved edits to 1 file from nerd's editor."), "the count, as the window says it: {out}");
    assert!(!instance(&env, "2").exists() && !instance(&env, ".gone-2").exists());
    assert!(answers(&env.socket), "server 1 runs on");
    assert!(std::fs::read_to_string(own_root(&env).join("daemon.log")).unwrap_or_default().contains("server 2 removed"));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn remove_is_refused_from_inside_a_pane() {
    let (env, _daemon) = own_server("rm-pane", false, &[]);
    stopped_server(&env, "2");
    let mut client = connect(&env, 200, 50);
    own_wait(&env, &mut client, "attached: 200x50");
    type_line(&mut client, &format!("'{}' --remove 2 2>\"$HOME/out\"; echo $? >\"$HOME/rc\"", env!("CARGO_BIN_EXE_nerd")));
    let rc = env.dir.join("rc");
    assert!(wait_reading(&mut client, Duration::from_secs(10), || std::fs::read_to_string(&rc).is_ok_and(|s| s.ends_with('\n'))), "{}", own_log(&env));
    assert_eq!(std::fs::read_to_string(env.dir.join("out")).unwrap(), "nerd: refused: remove from inside a pane\n");
    assert_eq!(std::fs::read_to_string(&rc).unwrap(), "1\n");
    assert!(instance(&env, "2").join("session.json").exists(), "nothing went");
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// `nerd --remove --stopped` at its question, over servers 1 to 3 of a HOME where none runs.
fn remove_stopped(name: &str) -> (Env, Tty) {
    let env = stopped_home(name, true);
    for id in ["1", "2", "3"] {
        stopped_server(&env, id);
    }
    std::fs::write(instance(&env, "1").join("unsaved.json"), r#"{"files": [{"path": "/a"}, {"path": "/b"}]}"#).unwrap();
    std::fs::write(instance(&env, "3").join("unsaved.json"), r#"{"files": [{"path": "/c"}]}"#).unwrap();
    let root = at_root(&env.dir);
    let tty = nerd_in_tty(&env.dir, &["--remove", "--stopped"], &[("NERD_STATE_DIR", root.to_str().unwrap())]);
    let screen = tty.until("[y/N]");
    assert!(screen.contains("Remove these 3 stopped servers, each with its layout"), "{screen}");
    assert!(screen.replace(['\r', '\n'], "").contains("That includes unsaved edits to 3 files from nerd's editor."), "the count, as the window says it: {screen}");
    for id in ["1", "2", "3"] {
        assert!(screen.contains(&format!("{id} ({id}): {}", env.dir.join(format!("proj{id}")).display())), "{screen}");
    }
    (env, tty)
}

#[test]
fn remove_stopped_takes_each_on_yes_and_refuses_one_started_after_the_list() {
    let (env, mut tty) = remove_stopped("rm-yes");
    let _two = start_own(&env, "2");
    tty.press(b"y\r");
    let screen = tty.until("1 not removed");
    assert!(screen.contains("1 removed (") && screen.contains("3 removed (") && screen.contains("refused: 2 is running"), "{screen}");
    assert!(!tty.exit().success(), "a server kept is a failure to say");
    assert!(!instance(&env, "1").exists() && !instance(&env, "3").exists());
    assert!(answers(&instance(&env, "2").join("nerd.sock")) && instance(&env, "2").join("session.json").exists(), "the one that started keeps its folder");
    drop(tty);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Server 1 is the test, playing a server of this build; server 2 is real.
#[test]
fn a_switch_marker_makes_the_client_server_2_s_in_the_same_terminal_and_process() {
    use std::io::BufRead as _;
    let env = stopped_home("switch", false);
    stopped_server(&env, "2");
    let _two = start_own(&env, "2");
    let listener = std::os::unix::net::UnixListener::bind(&env.socket).unwrap();
    let mut tty = nerd_in_tty(&env.dir, &["--resume", "1"], &[]);
    let (one, _) = listener.accept().unwrap();
    let mut hello = String::new();
    std::io::BufReader::new(&one).read_line(&mut hello).unwrap();
    assert!(hello.contains(r#""switches":true"#) && hello.contains(r#""connects":true"#), "{hello}");
    let pid = tty.child.id();
    assert_eq!(nix::sys::socket::getsockopt(&one, nix::sys::socket::sockopt::LocalPeerPid).unwrap(), pid as i32);

    (&one).write_all(b"\x1b[2J\x1b[Hserver one here\x1b_nerd;switch:2\x1b\\").unwrap();
    tty.until("spaces");
    let log = |id: &str| std::fs::read_to_string(instance(&env, id).join("daemon.log")).unwrap_or_default();
    assert!(log("1").contains("] left: switching to server 2\n"), "{}", log("1"));
    let attached = log("2").lines().find(|l| l.contains(" attached: ")).map(str::to_string).unwrap_or_default();
    assert!(attached.contains(&format!("client pid {pid} ")), "the same process attached to server 2: {}", log("2"));
    assert!(log("2").contains(&format!("client[{pid}] started in")), "{}", log("2"));
    let mut rest = Vec::new();
    let _ = (&one).read_to_end(&mut rest);
    assert!(rest.is_empty(), "the client let go of server 1 and sent it nothing more");
    assert!(tty.child.try_wait().unwrap().is_none());
    stop_own(&env.dir, &["2"]);
    assert!(tty.exit().success());
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// After Update… the window that shows server 1 leaves and attaches again as the same process, now the installed
/// build; the server nothing was done in is not taken for one whose last session left.
#[test]
fn after_an_update_a_window_that_switches_reopens_itself_and_the_server_stays() {
    let (env, mut daemon) = own_server("upd-reopen", true, &[]);
    let mut tty = nerd_in_tty(&env.dir, &["--resume", "1"], &[]);
    tty.until("spaces");
    // A pane still starting would keep the server anyway.
    tty.press(b"echo up-$((40+2))\r");
    tty.until("up-42");
    let pid = tty.child.id();
    let (ok, out) = nerd_in(&env.dir, &["--update", "1"]);
    assert!(ok, "{out}");
    let attached = |log: &str| log.lines().filter(|l| l.contains(" attached: ") && l.contains(&format!("client pid {pid} "))).count();
    let deadline = Instant::now() + Duration::from_secs(10);
    while attached(&own_log(&env)) < 2 {
        assert!(Instant::now() < deadline, "the window did not come back: {}", own_log(&env));
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = own_log(&env);
    assert!(log.contains("asked to reopen itself on this build"), "{log}");
    assert!(log.contains(&format!("client[{pid}] left: switching to server 1\n")), "{log}");
    assert_eq!(log.matches(&format!("client[{pid}] started in")).count(), 2, "{log}");
    assert!(log.contains("reopens itself on this build"), "{log}");
    assert!(daemon.0.try_wait().unwrap().is_none() && !log.contains("discarded: nothing was done"), "{log}");
    assert!(own_folder(&env).join("untouched").exists(), "the reopen does not make it a server to keep");
    assert!(tty.child.try_wait().unwrap().is_none());
    drop(tty);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A window of a build that cannot switch keeps its socket across Update…, as before.
#[test]
fn after_an_update_a_window_that_cannot_switch_is_not_asked_to_reopen() {
    let (env, _daemon) = own_server("upd-old", false, &[]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut client = loop {
        match UnixStream::connect(&env.socket) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < deadline, "{e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let hello = serde_json::json!({"Hello": {"cwd": env.dir, "cols": 80, "rows": 24, "connects": true}});
    client.write_all(format!("{hello}\n").as_bytes()).unwrap();
    own_wait(&env, &mut client, "attached: 80x24");
    ClientMsg::Update.write_to(&mut client).unwrap();
    let got = read_until(&mut client, b"nerd;switch:", Duration::from_secs(5));
    let log = own_log(&env);
    assert!(log.contains("carried over"), "{log}");
    assert!(!has(&got, b"nerd;switch:") && !log.contains("asked to reopen"), "{log}");
    stop_own(&env.dir, &["1"]);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A client that offers Command keys is told it may send them, on attach and again by the build an Update hands it to.
#[test]
fn a_client_that_offers_command_keys_is_allowed_them_across_an_update() {
    const COMMAND_KEYS: &[u8] = b"\x1b_nerd;command-keys\x1b\\";
    let (env, _daemon) = own_server("cmd-keys", false, &[]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut plain = loop {
        match UnixStream::connect(&env.socket) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < deadline, "{e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let hello = serde_json::json!({"Hello": {"cwd": env.dir, "cols": 80, "rows": 24}});
    plain.write_all(format!("{hello}\n").as_bytes()).unwrap();
    // Said before the first frame, so a second of frames would hold it.
    let got = read_until(&mut plain, COMMAND_KEYS, Duration::from_secs(1));
    assert!(has(&got, b"\x1b[") && !has(&got, COMMAND_KEYS), "a client that did not offer them is never told");
    let mut client = UnixStream::connect(&env.socket).unwrap();
    let hello = serde_json::json!({"Hello": {"cwd": env.dir, "cols": 80, "rows": 24, "command_keys": true}});
    client.write_all(format!("{hello}\n").as_bytes()).unwrap();
    assert!(has(&read_until(&mut client, COMMAND_KEYS, Duration::from_secs(5)), COMMAND_KEYS), "{}", own_log(&env));
    ClientMsg::Update.write_to(&mut client).unwrap();
    // Taken back before the exec, since the build on disk may type them into panes; that build gives them again.
    let got = read_until(&mut client, COMMAND_KEYS, Duration::from_secs(10));
    let at = |m: &[u8]| got.windows(m.len()).position(|w| w == m);
    assert!(at(b"\x1b_nerd;command-keys:off\x1b\\") < at(COMMAND_KEYS) && at(b"\x1b_nerd;command-keys:off\x1b\\").is_some(), "{}", own_log(&env));
    // The new build logs the handover just after it speaks.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !own_log(&env).contains("carried over") {
        assert!(Instant::now() < deadline, "the marker came from no new build: {}", own_log(&env));
        std::thread::sleep(Duration::from_millis(50));
    }
    stop_own(&env.dir, &["1"]);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn remove_stopped_takes_nothing_on_no() {
    let (env, mut tty) = remove_stopped("rm-no");
    tty.press(b"n\r");
    tty.until("nothing removed");
    assert!(tty.exit().success());
    assert!(["1", "2", "3"].iter().all(|id| instance(&env, id).join("session.json").exists()));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// `nerd --disconnect` as the server hears it: every line it writes back until EOF.
fn disconnect_all(env: &Env) -> String {
    let mut s = UnixStream::connect(&env.socket).unwrap();
    ClientMsg::DisconnectAll.write_to(&mut s).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

#[test]
fn disconnect_ends_the_client_on_screen_and_the_server_stays() {
    let env = setup_env("disconnect");
    let _daemon = spawn_daemon(&env);
    assert_eq!(disconnect_all(&env), "ok\nnobody was connected\n");

    let mut remote = connect_remote(&env);
    assert!(has(&read_until(&mut remote, ARMED, Duration::from_secs(5)), ARMED), "{}", daemon_log(&env));
    read_until(&mut remote, b"\x00", Duration::from_millis(500));
    let summary = disconnect_all(&env);
    assert!(summary.starts_with("ok\nended: ") && summary.contains(" disconnected at "), "{summary}");
    let rest = read_until(&mut remote, BYE, Duration::from_secs(5));
    let text = String::from_utf8_lossy(&rest);
    assert!(text.contains("disconnected from a terminal on this Mac. Reattach with `nerd --remote studio 1`.") && has(&rest, BYE), "{text}");

    // The next client to come is live: the server and its panes are still there.
    let mut next = connect(&env, 80, 24);
    assert!(wait_for(&mut next, "spaces", Duration::from_secs(5)), "the server is gone: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn disconnect_reaches_a_client_carried_over_an_update() {
    let env = setup_env("disconnect-update");
    let _daemon = spawn_daemon(&env);
    let mut remote = connect_remote(&env);
    assert!(has(&read_until(&mut remote, ARMED, Duration::from_secs(5)), ARMED), "{}", daemon_log(&env));
    ClientMsg::Update.write_to(&mut remote).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    // Read on as a real client does: a full socket would time the farewell out.
    while Instant::now() < deadline && !daemon_log(&env).contains("carried over") {
        read_until(&mut remote, b"\x00", Duration::from_millis(50));
    }
    assert!(daemon_log(&env).contains("carried over"), "no handover: {}", daemon_log(&env));
    read_until(&mut remote, b"\x00", Duration::from_millis(500));
    let summary = disconnect_all(&env);
    assert!(summary.contains(" disconnected at "), "{summary}");
    let rest = read_until(&mut remote, BYE, Duration::from_secs(5));
    assert!(has(&rest, b"disconnected from a terminal on this Mac") && has(&rest, BYE), "{}", String::from_utf8_lossy(&rest));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// `nerd --disconnect 1` against a stand-in server that reads the request and then does `answer` with the socket.
fn disconnect_against(name: &str, answer: fn(UnixStream)) -> String {
    let env = setup_env(name);
    let listener = std::os::unix::net::UnixListener::bind(&env.socket).unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            // The whole line, as a server reads it: the request comes in two writes.
            let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(&s), &mut String::new());
            answer(s);
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .args(["--disconnect", "1"])
        .env("HOME", &env.dir)
        .env("NERD_STATE_DIR", &env.dir)
        .env("NERD_SOCKET", &env.socket)
        .output()
        .expect("nerd ran");
    let _ = std::fs::remove_dir_all(&env.dir);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_server_that_closes_on_disconnect_is_called_older_not_empty() {
    // An older build: it reads the line it does not know and closes.
    let text = disconnect_against("disconnect-old", drop);
    assert!(text.contains("1: this server is older than this nerd"), "{text}");
    assert!(!text.contains("nobody was connected"), "{text}");
}

#[test]
fn a_server_that_never_answers_is_called_older_after_the_wait() {
    let started = Instant::now();
    let text = disconnect_against("disconnect-silent", |s| {
        std::thread::sleep(Duration::from_secs(8));
        drop(s);
    });
    assert!(text.contains("1: this server is older than this nerd") && started.elapsed() < Duration::from_secs(7), "{text}");
}

#[test]
fn a_summary_slowed_by_a_stalled_client_still_arrives() {
    // A server from before the non-blocking farewell waits out a 3 s write timeout for each of the farewell and BYE to a client that never reads.
    let text = disconnect_against("disconnect-slow", |mut s| {
        s.write_all(b"ok\n").unwrap();
        std::thread::sleep(Duration::from_secs(6));
        let _ = s.write_all(b"ended: 22:50 this Mac directly disconnected at 22:50\n");
    });
    assert!(text.contains("1: ended: 22:50 this Mac directly disconnected at 22:50"), "{text}");
    assert!(!text.contains("did not say"), "{text}");

    let text = disconnect_against("disconnect-cut", |mut s| {
        s.write_all(b"ok\n").unwrap();
    });
    assert!(text.contains("1: disconnected, but the server did not say whom it ended"), "{text}");
}

fn type_line(w: &mut impl Write, line: &str) {
    for c in line.chars() {
        send_key(w, c);
    }
    send_enter(w);
}

/// Panes in the saved session, which the server rewrites within 250 ms of a change.
fn saved_panes(env: &Env) -> Option<usize> {
    let text = std::fs::read_to_string(env.dir.join("session.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(v["spaces"].as_array()?.iter().flat_map(|s| s["tabs"].as_array().into_iter().flatten()).map(|t| t["panes"].as_array().map_or(0, Vec::len)).sum())
}

/// Polls `done` while reading the client, as a real one does: a full socket would drop it.
fn wait_reading(stream: &mut UnixStream, timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        read_until(stream, b"\x00", Duration::from_millis(20));
    }
    done()
}

fn update_and_wait(env: &Env, client: &mut UnixStream) {
    ClientMsg::Update.write_to(client).unwrap();
    assert!(wait_reading(client, Duration::from_secs(5), || daemon_log(env).contains("carried over")), "no handover: {}", daemon_log(env));
}

#[test]
fn exit_closes_the_pane() {
    let env = setup_env("exit");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(5), || saved_panes(&env) == Some(1)), "{:?}", saved_panes(&env));
    type_line(&mut client, "exit");
    assert!(wait_reading(&mut client, Duration::from_secs(5), || saved_panes(&env) == Some(0)), "the pane outlived its shell: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn after_an_update_typing_reaches_the_pane_and_exit_still_closes_it() {
    let env = setup_env("update-exit");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    update_and_wait(&env, &mut client);
    type_line(&mut client, "echo UPD-$((40+2))");
    assert!(wait_for(&mut client, "UPD-42", Duration::from_secs(5)), "typing after the update did not reach the pane: {}", daemon_log(&env));
    type_line(&mut client, "exit");
    assert!(wait_reading(&mut client, Duration::from_secs(5), || saved_panes(&env) == Some(0)), "the pane outlived its shell after the update: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_shell_that_exits_during_an_update_closes_its_pane() {
    let env = setup_env("update-dies");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let pidfile = env.dir.join("shell.pid");
    type_line(&mut client, &format!("echo $$ > {}", pidfile.display()));
    assert!(wait_reading(&mut client, Duration::from_secs(5), || std::fs::read_to_string(&pidfile).is_ok_and(|s| s.ends_with('\n'))));
    let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();

    // Killed between the old build's last turn and the new build taking the panes.
    ClientMsg::Update.write_to(&mut client).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !daemon_log(&env).contains(", exec ") {
        assert!(Instant::now() < deadline, "no handover: {}", daemon_log(&env));
        std::thread::sleep(Duration::from_millis(1));
    }
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL).unwrap();
    assert!(wait_reading(&mut client, Duration::from_secs(5), || daemon_log(&env).contains("carried over")), "{}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(5), || saved_panes(&env) == Some(0)), "the dead shell's pane stayed: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Plays an older build before an Update: a real broker, one pane whose own process is `argv`, its handover file, and
/// `client` as the screen client. `protocol`: the broker's, 0 for one that can only open panes; `extra`: variables of
/// both the broker and the server.
fn adopt_command_pane(env: &Env, argv: &[&str], client: Option<&UnixStream>, protocol: u32, extra: &[(&str, std::ffi::OsString)]) -> (DaemonGuard, DaemonGuard) {
    adopt_installing(env, argv, client, protocol, extra, None)
}

/// `install`: a script the broker runs as the older build's release install.
fn adopt_installing(env: &Env, argv: &[&str], client: Option<&UnixStream>, protocol: u32, extra: &[(&str, std::ffi::OsString)], install: Option<&str>) -> (DaemonGuard, DaemonGuard) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::process::CommandExt as _;
    let (ours, theirs) = UnixStream::pair().unwrap();
    let theirs_fd = theirs.as_raw_fd();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nerd"));
    unsafe {
        cmd.pre_exec(move || nix::unistd::dup2(theirs_fd, 3).map(|_| ()).map_err(std::io::Error::from));
    }
    let broker = DaemonGuard(cmd.arg("--broker").env("HOME", &env.dir).env("NERD_BROKER_FD", "3").envs(extra.iter().map(|(k, v)| (k, v))).stdin(std::process::Stdio::null()).spawn().unwrap());
    drop(theirs);

    let req = serde_json::json!({"Spawn": {"id": 1, "argv": argv, "cwd": env.dir, "cols": 80, "rows": 24, "env": [["TERM", "xterm-256color"]]}});
    (&ours).write_all(format!("{req}\n").as_bytes()).unwrap();
    let mut buf = [0u8; 512];
    let mut cmsg = nix::cmsg_space!(RawFd);
    let mut iov = [std::io::IoSliceMut::new(&mut buf)];
    let msg = nix::sys::socket::recvmsg::<()>(ours.as_raw_fd(), &mut iov, Some(&mut cmsg), nix::sys::socket::MsgFlags::empty()).unwrap();
    let mut master = None;
    for c in msg.cmsgs().unwrap() {
        if let nix::sys::socket::ControlMessageOwned::ScmRights(fds) = c {
            master = Some(unsafe { OwnedFd::from_raw_fd(fds[0]) });
        }
    }
    let bytes = msg.bytes;
    let master = master.expect("the broker sent no master");
    nix::fcntl::fcntl(master.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC)).unwrap();
    let rep: serde_json::Value = serde_json::from_slice(buf[..bytes].split(|b| *b == b'\n').next().unwrap()).unwrap();
    let pid = rep["Spawned"]["pid"].as_u64().expect("spawned");
    if let Some(script) = install {
        let req = serde_json::json!({"Exec": {"id": 77, "argv": ["/bin/sh", "-c", script], "env": [], "cwd": env.dir}});
        (&ours).write_all(format!("{req}\n").as_bytes()).unwrap();
    }

    let listener = std::os::unix::net::UnixListener::bind(&env.socket).unwrap();
    let mut fds = vec![master.as_raw_fd(), ours.as_raw_fd(), listener.as_raw_fd()];
    fds.extend(client.map(|c| c.as_raw_fd()));
    let pane = serde_json::json!({"id": 1, "cwd": env.dir, "argv": argv, "agent_session": null, "title": null, "cols": 80, "rows": 24});
    let tab = serde_json::json!({"name": null, "layout": {"Pane": 1}, "panes": [pane], "focused": 1});
    let handover = serde_json::json!({
        "snapshot": {"version": 2, "spaces": [{"name": null, "cwd": env.dir, "tabs": [tab]}]},
        "panes": [{"id": 1, "fd": fds[0], "pid": pid, "cols": 80, "rows": 24, "scroll": 0, "alive": true}],
        "broker_fd": fds[1], "broker_pid": broker.0.id(), "broker_protocol": protocol, "installing": install.map(|_| (77, false)), "listener_fd": fds[2], "client": fds.get(3).map(|fd| serde_json::json!([1, fd, 80, 24, false])),
    });
    std::fs::write(env.dir.join("handover.json"), handover.to_string()).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nerd"));
    // Only this child inherits them: a handover passes descriptors across exec, not in a file.
    unsafe {
        cmd.pre_exec(move || {
            nix::unistd::setsid()?;
            for &fd in &fds {
                nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()))?;
            }
            Ok(())
        });
    }
    let daemon = cmd
        .arg("--daemon")
        .env("TERM", "xterm-256color")
        .env("HOME", &env.dir)
        .env("NERD_STATE_DIR", &env.dir)
        .env("NERD_SOCKET", &env.socket)
        .env("NERD_HANDOVER", "1")
        .env("SHELL", "/bin/sh")
        .envs(extra.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    (DaemonGuard(daemon), broker)
}

/// An older broker leaves within a second of its last child, and one can be its own `ps`, which can hang for a minute.
const LEAVES: Duration = Duration::from_secs(90);

/// The broker this build started after the server's `n`th update.
fn renewed(env: &Env, client: &mut UnixStream, n: usize) -> i32 {
    let pids = || daemon_log(env).lines().filter_map(|l| l.split_once("broker pid ")?.1.split_once(" of this build starts new panes and plugins")?.0.parse().ok()).collect::<Vec<i32>>();
    assert!(wait_reading(client, Duration::from_secs(30), || pids().len() >= n), "no broker of this build: {}", daemon_log(env));
    pids()[n - 1]
}

fn ps(what: &str, pid: i32) -> String {
    let out = Command::new("ps").args(["-o", &format!("{what}="), "-p", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn parent(pid: i32) -> i32 {
    ps("ppid", pid).parse().unwrap_or(0)
}

/// What `cmd` prints in the pane the keys go to. Short: a pane still starting takes 256 keys.
fn answer(env: &Env, client: &mut UnixStream, cmd: &str) -> String {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!("answer{}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let f = env.dir.join(&name);
    type_line(client, &format!("{{ {cmd}; }} >~/{name}.tmp; mv ~/{name}.tmp ~/{name}"));
    let t = Instant::now();
    let mut seen = Vec::new();
    while !f.exists() {
        assert!(t.elapsed() < Duration::from_secs(20), "{cmd}: the pane does not answer: {}\n{}", String::from_utf8_lossy(&strip_ansi(&seen).0), daemon_log(env));
        seen.extend(read_until(client, b"\x00", Duration::from_millis(20)));
    }
    read(&f).trim().to_string()
}

/// The broker the pane the keys go to runs under.
fn broker_here(env: &Env, client: &mut UnixStream) -> i32 {
    answer(env, client, "echo $PPID").parse().unwrap()
}

/// A new pane beside this one; the keys go to it.
fn split(client: &mut UnixStream) {
    key(client, KeyCode::Char('\\'), KeyModifiers::ALT);
}

/// The keys to the pane beside this one.
fn go(client: &mut UnixStream, to: KeyCode) {
    key(client, to, KeyModifiers::ALT | KeyModifiers::SHIFT);
}

/// Closes the pane the keys go to, the way its person does.
fn close(env: &Env, client: &mut UnixStream) {
    let shell: i32 = answer(env, client, "echo $$").parse().unwrap();
    type_line(client, "exit");
    assert!(wait_reading(client, Duration::from_secs(15), || gone(shell)), "the shell stayed: {}", daemon_log(env));
}

/// Asks for the server's `n`th update and waits until it has taken over.
fn update(env: &Env, client: &mut UnixStream, n: usize) {
    ClientMsg::Update.write_to(client).unwrap();
    assert!(wait_reading(client, Duration::from_secs(20), || daemon_log(env).matches("carried over").count() >= n), "no handover: {}", daemon_log(env));
}

/// A server just updated from an older build, with one pane, and its client.
fn updated(name: &str, protocol: u32, extra: &[(&str, std::ffi::OsString)]) -> (Env, DaemonGuard, DaemonGuard, UnixStream) {
    let env = setup_env(name);
    let (daemon, old) = adopt_command_pane(&env, &["/bin/sh"], None, protocol, extra);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(15)), "no frame: {}", daemon_log(&env));
    (env, daemon, old, client)
}

#[test]
fn after_an_update_a_new_pane_runs_under_a_new_broker_and_the_old_pane_stays_usable() {
    let (env, _daemon, old, mut client) = updated("renew-pane", 1, &[]);
    let was = old.0.id() as i32;
    let now = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), now, "{}", daemon_log(&env));
    assert_ne!(now, was);
    assert!(ps("args", now).ends_with("nerd --broker"), "the hooks know a pane by it: {}", ps("args", now));

    go(&mut client, KeyCode::Left);
    assert_eq!(broker_here(&env, &mut client), was, "the old pane was moved");
    let size = answer(&env, &mut client, "stty size");
    ClientMsg::Event(Event::Resize(160, 40)).write_to(&mut client).unwrap();
    let t = Instant::now();
    while answer(&env, &mut client, "stty size") == size {
        assert!(t.elapsed() < Duration::from_secs(10), "the old pane was not resized: {size}");
    }
    close(&env, &mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(5), || saved_panes(&env) == Some(1)), "{}", daemon_log(&env));
    assert_eq!(broker_here(&env, &mut client), now);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn an_older_broker_leaves_with_its_last_pane_and_the_new_one_goes_on() {
    let (env, _daemon, mut old, mut client) = updated("renew-leave", 1, &[]);
    let now = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), now);
    assert!(!wait_reading(&mut client, Duration::from_secs(3), || old.0.try_wait().unwrap().is_some()), "it left its pane: {}", daemon_log(&env));
    go(&mut client, KeyCode::Left);
    close(&env, &mut client);
    // This test is its parent, and so the one to reap it.
    assert!(wait_reading(&mut client, LEAVES, || old.0.try_wait().unwrap().is_some()), "it stays: {}", daemon_log(&env));
    assert!(daemon_log(&env).contains(&format!("broker pid {} left: nothing of it runs", old.0.id())), "{}", daemon_log(&env));

    assert_eq!(broker_here(&env, &mut client), now, "the new pane");
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), now, "a further pane");
    close(&env, &mut client);
    let said = "pane 3 closed: its process left (code 0)";
    assert!(wait_reading(&mut client, Duration::from_secs(5), || daemon_log(&env).contains(said)), "its end was not told: {}", daemon_log(&env));
    assert!(!daemon_log(&env).contains(" ended: "), "its leaving is no failure: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// The hook tells a nerd pane by an ancestor whose arguments end in ` --broker`.
#[test]
fn the_hook_still_speaks_for_a_pane_of_the_new_broker() {
    let home = setup_env("renew-hook");
    // The hook writes only under nerd's folder for this HOME, so the state root is that folder.
    let env = Env { dir: home.dir.join("Library/Application Support/nerd"), socket: home.socket.clone() };
    std::fs::create_dir_all(home.dir.join(".claude")).unwrap();
    let mut install = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .arg("--install-hook")
        .env("HOME", &home.dir)
        .env("NERD_STATE_DIR", &env.dir)
        .env_remove("NERD_SOCKET")
        .env_remove("NERD_INSTANCE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    install.stdin.take().unwrap().write_all(b"y\n").unwrap();
    assert!(install.wait().unwrap().success());
    let found = Command::new("find").arg(&home.dir).args(["-name", "nerd-agent-state.sh"]).output().unwrap();
    let hook = String::from_utf8_lossy(&found.stdout).lines().next().expect("no hook script").to_string();

    let daemon = spawn_daemon_in(&home, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &[("NERD_STATE_DIR", env.dir.clone().into_os_string())]);
    let mut client = connect(&home, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let first = broker_here(&home, &mut client);
    assert_eq!(parent(first), daemon.0.id() as i32);
    update(&env, &mut client, 1);
    let now = renewed(&env, &mut client, 1);
    split(&mut client);
    std::fs::write(home.dir.join("say"), format!("rm -f \"$NERD_STATE/$NERD_PANE\"; echo '{{}}' | '{hook}' $1; cat \"$NERD_STATE/$NERD_PANE\"\n")).unwrap();
    let says = |client: &mut UnixStream, word: &str| answer(&home, client, &format!("sh ~/say {word}; echo $PPID"));
    assert_eq!(says(&mut client, "working"), format!("working\n{now}"), "{}", daemon_log(&env));
    go(&mut client, KeyCode::Left);
    close(&home, &mut client);
    assert!(wait_reading(&mut client, LEAVES, || gone(first)), "the first broker stays: {}", daemon_log(&env));
    assert_eq!(parent(now), 1, "nobody nerd runs is its parent now");
    assert_eq!(says(&mut client, "idle"), format!("idle\n{now}"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&home.dir);
}

#[test]
fn a_second_update_makes_a_third_broker_and_each_leaves_with_its_own_last_pane() {
    let env = setup_env("renew-twice");
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 150, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let first = broker_here(&env, &mut client);
    update(&env, &mut client, 1);
    let second = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), second);
    update(&env, &mut client, 2);
    let third = renewed(&env, &mut client, 2);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), third);
    wait_reading(&mut client, Duration::from_secs(3), || false);
    assert!([first, second, third].iter().all(|b| !gone(*b)), "one left its pane: {}", daemon_log(&env));

    go(&mut client, KeyCode::Left);
    assert_eq!(broker_here(&env, &mut client), second);
    close(&env, &mut client);
    // Not a zombie either: the kernel still finds one.
    assert!(wait_reading(&mut client, LEAVES, || gone(second)), "the middle one stays: {}", daemon_log(&env));
    assert!(!gone(first) && !gone(third), "{}", daemon_log(&env));
    go(&mut client, KeyCode::Right);
    assert_eq!(broker_here(&env, &mut client), third);
    go(&mut client, KeyCode::Left);
    assert_eq!(broker_here(&env, &mut client), first);

    // The server's own child: gone only once the server has reaped it.
    close(&env, &mut client);
    assert!(wait_reading(&mut client, LEAVES, || gone(first)), "the first one stays: {} {}", ps("stat", first), daemon_log(&env));
    assert_eq!(broker_here(&env, &mut client), third);
    let shell: i32 = answer(&env, &mut client, "echo $$").parse().unwrap();
    stop_and_wait(&env, &mut daemon);
    let t = Instant::now();
    while !(gone(third) && gone(shell)) {
        assert!(t.elapsed() < Duration::from_secs(10), "the last one outlived the server");
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Every way a plugin starts, right after an update, before the new broker is there.
fn plugins_wait_for_the_new_broker(name: &str, protocol: u32) {
    let env = setup_env(name);
    let plugin = |name: &str, events: &[&str], more: (&str, serde_json::Value)| {
        let mut m = test_plugin(name, events, events, "ping");
        m[more.0] = more.1;
        install_plugin(&env, name, m)
    };
    let badge = plugin("badge", &["pane_opened"], ("badges", serde_json::json!(["tab"])));
    let viewer = plugin("viewer", &["preview_request"], ("previews", serde_json::json!([{ "extensions": ["xyz"] }])));
    // The menu's last: the others have no command.
    let zlazy = plugin("zlazy", &["command"], ("title", "Z".into()));
    for p in ["badge", "viewer"] {
        let f = env.dir.join("plugins").join(p).join("plugin.json");
        let mut m: serde_json::Value = serde_json::from_str(&read(&f)).unwrap();
        m.as_object_mut().unwrap().remove("commands");
        std::fs::write(f, m.to_string()).unwrap();
    }
    std::fs::write(env.dir.join("a.xyz"), "plain\n").unwrap();
    let (_daemon, old) = adopt_command_pane(&env, &["/bin/sh"], None, protocol, &[("NERD_BROKER_DELAY_MS", "4000".into())]);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(10)), "no frame: {}", daemon_log(&env));
    run_last_menu_item(&mut client);
    wait_reading(&mut client, Duration::from_millis(300), || false);
    assert!(!daemon_log(&env).contains("of this build starts"), "the command came too late to test the wait: {}", daemon_log(&env));
    assert!([&badge, &viewer, &zlazy].iter().all(|d| plugin_pid(d).is_none()), "one did not wait: {}", daemon_log(&env));

    let now = renewed(&env, &mut client, 1);
    let heard = |d: &std::path::Path, what: &str| read(&d.join("events.log")).contains(what);
    assert!(wait_reading(&mut client, Duration::from_secs(20), || heard(&zlazy, "\"id\":\"ping\"")), "the menu's command was lost: {}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(20), || heard(&badge, "\"event\":\"pane_opened\",\"pane\":1")), "{}", daemon_log(&env));
    split(&mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(20), || heard(&badge, "\"event\":\"pane_opened\",\"pane\":2")), "{}", daemon_log(&env));
    key(&mut client, KeyCode::Char('t'), KeyModifiers::ALT);
    let t = Instant::now();
    while !heard(&viewer, "a.xyz") {
        assert!(t.elapsed() < Duration::from_secs(30), "no preview asked for: {}", daemon_log(&env));
        key(&mut client, KeyCode::Down, KeyModifiers::NONE);
        wait_reading(&mut client, Duration::from_millis(300), || false);
    }
    assert_eq!([&badge, &viewer, &zlazy].map(|d| parent(plugin_pid(d).unwrap())), [now; 3], "not under the new broker, the old one is {}: {}", old.0.id(), daemon_log(&env));
    assert!(!daemon_log(&env).contains("not started") && !daemon_log(&env).contains("crash"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn plugins_asked_for_during_an_update_from_a_build_with_plugins_start_under_the_new_broker() {
    plugins_wait_for_the_new_broker("renew-plugins-1", 1);
}

#[test]
fn plugins_asked_for_during_an_update_from_a_build_before_plugins_start_under_the_new_broker() {
    plugins_wait_for_the_new_broker("renew-plugins-0", 0);
}

#[test]
fn a_pane_of_either_broker_cannot_stop_the_server_not_even_during_a_further_update() {
    let env = setup_env("renew-inside");
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let first = broker_here(&env, &mut client);
    update(&env, &mut client, 1);
    let second = renewed(&env, &mut client, 1);
    split(&mut client);
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_nerd"), env.dir.join("n")).unwrap();
    let stop = "~/n --stop 1 2>&1";
    let refused = "nerd: refused: stop from inside a pane";
    assert_eq!((broker_here(&env, &mut client), answer(&env, &mut client, stop).as_str()), (second, refused), "{}", daemon_log(&env));
    go(&mut client, KeyCode::Left);
    assert_eq!((broker_here(&env, &mut client), answer(&env, &mut client, stop).as_str()), (first, refused), "{}", daemon_log(&env));
    close(&env, &mut client);
    assert!(wait_reading(&mut client, LEAVES, || gone(first)), "{}", daemon_log(&env));
    assert_eq!((parent(second), answer(&env, &mut client, stop).as_str()), (1, refused), "its broker is launchd's now: {}", daemon_log(&env));

    // A stop every 2 ms: some wait in the socket's queue while the server is replaced, and the new build reads them first.
    let script = env.dir.join("flood.pl");
    std::fs::write(&script, "use IO::Socket::UNIX; $SIG{PIPE} = 'IGNORE'; my @open;\nwhile (!-e $ARGV[1]) { my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]); if ($s) { print $s qq(\"Shutdown\"\\n); $s->flush; push @open, $s; shift @open if @open > 60; } select undef, undef, undef, 0.002; }\n").unwrap();
    let over = env.dir.join("flood-over");
    type_line(&mut client, "perl ~/flood.pl \"$NERD_SOCKET\" ~/flood-over &");
    let refusals = |log: &str| log.matches("refused stop from pid").count();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || refusals(&daemon_log(&env)) > 20), "no flood: {}", daemon_log(&env));
    update(&env, &mut client, 2);
    let third = renewed(&env, &mut client, 2);
    std::fs::write(&over, "").unwrap();
    let log = daemon_log(&env);
    let starting = &log[log.rfind(", exec ").unwrap()..log.rfind("server started").unwrap()];
    assert!(refusals(starting) > 0, "none was judged while the new build started, so nothing was tested: {starting}");
    assert!(daemon.0.try_wait().unwrap().is_none(), "a pane stopped the server: {log}");
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), third);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_new_broker_that_cannot_start_leaves_everything_to_the_older_one() {
    let env = setup_env("renew-never");
    let mut m = test_plugin("slot", &["command"], &["command"], "ping");
    m["badges"] = serde_json::json!(["tab"]);
    let data = install_plugin(&env, "slot", m);
    // A folder that is not empty where the new broker is to connect.
    std::fs::create_dir_all(env.dir.join("nerd.xsock/held")).unwrap();
    let (_daemon, old) = adopt_command_pane(&env, &["/bin/sh"], None, 1, &[("NERD_BROKER_RENEW_MS", "300".into())]);
    let mut client = connect(&env, 120, 30);
    let mut term = vt100::Parser::new(30, 120, 0);
    let last = |n: usize| daemon_log(&env).contains(&format!("; try {n} of 5"));
    let (ok, _) = screen_until(&mut client, &mut term, Duration::from_secs(20), |_| last(5));
    assert!(ok, "{}", daemon_log(&env));
    let (_, screen) = screen_until(&mut client, &mut term, Duration::from_secs(2), |_| false);
    assert!((1..=5).all(last) && daemon_log(&env).matches("the broker of this build did not start: ").count() == 5, "one line a try, and no sixth: {}", daemon_log(&env));
    assert!(screen.contains("spaces") && !screen.contains("broker") && !screen.contains("did not start"), "the person is told nothing: {screen}");

    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("plugin slot: connected")), "{}", daemon_log(&env));
    assert_eq!(parent(plugin_pid(&data).unwrap()), old.0.id() as i32);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), old.0.id() as i32);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_stop_ends_both_brokers_with_all_they_run_and_a_sigterm_ends_neither() {
    let env = setup_env("renew-stop");
    let mut m = test_plugin("slot", &["command"], &["command"], "ping");
    m["badges"] = serde_json::json!(["tab"]);
    let data = install_plugin(&env, "slot", m);
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let first = broker_here(&env, &mut client);
    let mut shells = vec![answer(&env, &mut client, "echo $$").parse::<i32>().unwrap()];
    update(&env, &mut client, 1);
    let second = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), second);
    shells.push(answer(&env, &mut client, "echo $$").parse().unwrap());

    for b in [first, second] {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(b), nix::sys::signal::Signal::SIGTERM).unwrap();
    }
    assert!(wait_reading(&mut client, Duration::from_secs(5), || daemon_log(&env).contains("a broker had SIGTERM")), "{}", daemon_log(&env));
    wait_reading(&mut client, Duration::from_secs(1), || false);
    assert!([first, second].iter().chain(&shells).all(|p| !gone(*p)), "{}", daemon_log(&env));
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), second, "it still opens panes");
    shells.push(answer(&env, &mut client, "echo $$").parse().unwrap());
    assert!(wait_reading(&mut client, Duration::from_secs(15), || plugin_pid(&data).is_some_and(|p| parent(p) == second)), "{}", daemon_log(&env));
    let plugin = plugin_pid(&data).unwrap();

    stop_and_wait(&env, &mut daemon);
    let t = Instant::now();
    while ![first, second].iter().chain(&shells).all(|p| gone(*p)) || !group_gone(plugin) {
        assert!(t.elapsed() < Duration::from_secs(10), "something outlived the server: brokers {first} {second}, shells {shells:?}, plugin {plugin}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_pane_does_not_get_the_new_brokers_token() {
    let (env, _daemon, _old, mut client) = updated("renew-token", 1, &[]);
    let now = renewed(&env, &mut client, 1);
    split(&mut client);
    let told = answer(&env, &mut client, "echo $PPID $NERD_PANE ${NERD_BROKER_TOKEN+token} ${NERD_BROKER_SOCK+socket} ${NERD_BROKER_SERVER+server}");
    assert_eq!(told, format!("{now} 2"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_new_broker_tells_its_token_only_to_the_server_that_asked_for_it() {
    let env = setup_env("renew-listener");
    let path = env.dir.join("x.sock");
    let me = std::process::id();
    for (server, told) in [(Some(me), "tok\n"), (Some(me + 1), ""), (None, "")] {
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nerd"));
        cmd.arg("--broker").env("HOME", &env.dir).env("NERD_BROKER_SOCK", &path).env("NERD_BROKER_TOKEN", "tok");
        cmd.env_remove("NERD_BROKER_SERVER").envs(server.map(|s| ("NERD_BROKER_SERVER", s.to_string())));
        let mut broker = cmd.stdin(std::process::Stdio::null()).spawn().unwrap();
        let (mut s, _) = listener.accept().unwrap();
        let mut got = [0u8; 4];
        let n = s.read(&mut got).unwrap();
        assert_eq!(std::str::from_utf8(&got[..n]).unwrap(), told, "server pid {server:?}, listener {me}");
        drop(s);
        let _ = broker.kill();
        let _ = broker.wait();
    }
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_second_update_while_the_first_still_starts_its_broker_ends_with_one_new_broker() {
    let env = setup_env("renew-overtaken");
    let mut daemon = slow_broker(&env, 1500, &[]);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(15)), "no frame: {}", daemon_log(&env));
    let first = broker_here(&env, &mut client);
    update(&env, &mut client, 1);
    assert!(!daemon_log(&env).contains("of this build starts"), "the first renewal was over too soon to overtake: {}", daemon_log(&env));
    update(&env, &mut client, 2);
    let now = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), now, "{}", daemon_log(&env));
    let helpers = || {
        let out = Command::new("ps").args(["-axww", "-o", "pid=,ppid=,args="]).output().unwrap();
        let all = String::from_utf8_lossy(&out.stdout).into_owned();
        all.lines().filter(|l| l.ends_with(" --broker")).filter_map(|l| {
            let mut w = l.split_whitespace().filter_map(|w| w.parse::<i32>().ok());
            Some((w.next()?, w.next()?))
        }).filter(|(_, parent)| *parent == first).map(|(pid, _)| pid).collect::<Vec<_>>()
    };
    assert!(wait_reading(&mut client, Duration::from_secs(20), || helpers() == [now]), "left of the first try: {:?}, {}", helpers(), daemon_log(&env));
    go(&mut client, KeyCode::Left);
    assert_eq!(broker_here(&env, &mut client), first, "{}", daemon_log(&env));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn when_the_new_broker_dies_the_older_one_serves_until_the_next_update() {
    let (env, _daemon, old, mut client) = updated("renew-dies", 1, &[("NERD_BROKER_DELAY_MS", "1500".into())]);
    let was = old.0.id() as i32;
    let now = renewed(&env, &mut client, 1);
    // Asked of the new broker, which dies before it answers.
    split(&mut client);
    wait_reading(&mut client, Duration::from_millis(300), || false);
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(now), nix::sys::signal::Signal::SIGKILL).unwrap();
    let failed = "pane 2: failed to launch /bin/sh with 1 argument: the broker did not answer";
    assert!(wait_reading(&mut client, Duration::from_secs(5), || daemon_log(&env).contains(failed)), "{}", daemon_log(&env));
    assert!(!daemon_log(&env).contains("can start no more programs"), "{}", daemon_log(&env));
    assert!(daemon_log(&env).contains(&format!("broker pid {now} ended: pid {was} starts new panes")), "{}", daemon_log(&env));

    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), was, "{}", daemon_log(&env));
    close(&env, &mut client);
    close(&env, &mut client);
    // With no pane left it is still the only one that can open the next.
    std::thread::sleep(Duration::from_secs(3));
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert_eq!(broker_here(&env, &mut client), was, "{}", daemon_log(&env));

    update(&env, &mut client, 1);
    let next = renewed(&env, &mut client, 2);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), next, "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_later_try_brings_the_new_broker_and_the_plugins_the_old_one_could_not_run() {
    let env = setup_env("renew-later");
    let mut m = test_plugin("slot", &["command"], &["command"], "ping");
    m["badges"] = serde_json::json!(["tab"]);
    let data = install_plugin(&env, "slot", m);
    let blocked = env.dir.join("nerd.xsock");
    std::fs::create_dir_all(blocked.join("held")).unwrap();
    let (_daemon, old) = adopt_command_pane(&env, &["/bin/sh"], None, 0, &[("NERD_BROKER_RENEW_MS", "4000".into())]);
    let mut client = connect(&env, 120, 30);
    let off = "plugin slot: not started: restart the server to enable plugins";
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("; try 1 of 5") && daemon_log(&env).contains(off)), "{}", daemon_log(&env));
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), old.0.id() as i32, "a pane does not wait for it");

    std::fs::remove_dir_all(&blocked).unwrap();
    let now = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), now, "{}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(15), || daemon_log(&env).contains("plugin slot: connected")), "{}", daemon_log(&env));
    assert_eq!(parent(plugin_pid(&data).unwrap()), now);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_release_install_from_before_an_update_still_says_how_it_ended() {
    let env = setup_env("renew-install");
    let script = "until [ -e install-go ]; do sleep 0.1; done; printf '{\"Installed\":\"nerd 9.9.9\"}' > release.tmp; mv release.tmp release.json; until [ -e install-end ]; do sleep 0.1; done";
    let (_daemon, mut old) = adopt_installing(&env, &["/bin/sh"], None, 1, &[], Some(script));
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let now = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), now);
    go(&mut client, KeyCode::Left);
    close(&env, &mut client);
    // A client of its own: only a whole first frame gives the parser the whole screen.
    let mut client = connect(&env, 120, 30);
    let mut term = vt100::Parser::new(30, 120, 0);
    let (_, screen) = screen_until(&mut client, &mut term, Duration::from_secs(4), |_| false);
    assert!(old.0.try_wait().unwrap().is_none(), "it left with the install under way: {}", daemon_log(&env));
    assert!(!screen.contains("helper ended"), "{screen}");

    std::fs::write(env.dir.join("install-go"), "").unwrap();
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("nerd 9.9.9 installed"));
    assert!(ok, "the answer was lost: {screen}\n{}", daemon_log(&env));
    assert!(!wait_reading(&mut client, Duration::from_secs(3), || old.0.try_wait().unwrap().is_some()), "it left before the run did: {}", daemon_log(&env));
    std::fs::write(env.dir.join("install-end"), "").unwrap();
    assert!(wait_reading(&mut client, LEAVES, || old.0.try_wait().unwrap().is_some()), "it stays: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_command_pane_from_before_an_update_gets_its_shell_back_from_the_new_broker() {
    let env = setup_env("renew-reshell");
    let (_daemon, mut old) = adopt_command_pane(&env, &["/usr/bin/head", "-n", "1"], None, 1, &[]);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let now = renewed(&env, &mut client, 1);
    type_line(&mut client, "one line and it ends");
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("pane 1: the command left (code 0), the shell is back")), "{}", daemon_log(&env));
    assert_eq!(answer(&env, &mut client, "echo $NERD_PANE $PPID"), format!("1 {now}"), "{}", daemon_log(&env));
    assert!(wait_reading(&mut client, LEAVES, || old.0.try_wait().unwrap().is_some()), "the pane kept its old broker: {}", daemon_log(&env));
    assert_eq!(answer(&env, &mut client, "echo $NERD_PANE $PPID"), format!("1 {now}"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn after_a_failed_update_both_brokers_and_the_plugins_go_on_and_their_sockets_stay_the_servers() {
    let env = setup_env("renew-failed");
    slot_plugin(&env, "slot", serde_json::json!({ "badges": ["tab"] }), "send.jsonl", &[]);
    let exe = env.dir.join("nerd");
    std::fs::copy(env!("CARGO_BIN_EXE_nerd"), &exe).unwrap();
    let daemon = spawn_daemon_without(&env, &exe, "xterm-256color", true, &[]);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let first = broker_here(&env, &mut client);
    update(&env, &mut client, 1);
    let second = renewed(&env, &mut client, 1);
    split(&mut client);
    assert_eq!(broker_here(&env, &mut client), second);
    assert!(wait_reading(&mut client, Duration::from_secs(15), || daemon_log(&env).contains("plugin slot: connected")), "{}", daemon_log(&env));

    // The exec finds nothing at the server's own path.
    std::fs::remove_file(&exe).unwrap();
    ClientMsg::Update.write_to(&mut client).unwrap();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("update failed")), "{}", daemon_log(&env));
    let open = Command::new("/usr/sbin/lsof").args(["+fg", "-a", "-U", "-p", &daemon.0.id().to_string()]).output().unwrap();
    let open = String::from_utf8_lossy(&open.stdout).into_owned();
    let sockets: Vec<&str> = open.lines().filter(|l| l.contains(" unix ")).collect();
    assert!(sockets.len() > 2 && sockets.iter().all(|l| l.contains("CX")), "a later child would get one of these: {open}");
    assert!(!gone(first) && !gone(second));
    assert_eq!(broker_here(&env, &mut client), second);
    go(&mut client, KeyCode::Left);
    assert_eq!(broker_here(&env, &mut client), first);
    // Asked for again is enough: `nerd --plugin-exec` is the binary that went.
    let again = || daemon_log(&env).split_once("update failed").unwrap().1.contains("plugin slot started: runs");
    assert!(wait_reading(&mut client, Duration::from_secs(5), again), "the plugin stays off: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_command_that_leaves_gives_the_shell_back_and_keeps_the_screen() {
    let env = setup_env("reshell");
    let _procs = adopt_command_pane(&env, &["/usr/bin/head", "-n", "1"], None, 0, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    type_line(&mut client, "AGENT-LINE");
    assert!(
        wait_reading(&mut client, Duration::from_secs(5), || daemon_log(&env).contains("pane 1: the command left (code 0), the shell is back")),
        "the shell did not come back: {}",
        daemon_log(&env)
    );
    type_line(&mut client, "echo SHELL-$((40+2))");
    assert!(wait_for(&mut client, "SHELL-42", Duration::from_secs(5)), "the new shell does not answer: {}", daemon_log(&env));
    assert_eq!(saved_panes(&env), Some(1), "the pane stays");
    // A new client gets the whole screen: what the command printed is still on it.
    let mut again = connect(&env, 80, 24);
    assert!(wait_for(&mut again, "AGENT-LINE", Duration::from_secs(5)), "the command's screen was lost");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_paste_into_a_stopped_program_does_not_stall_the_other_pane() {
    let env = setup_env("paste-stopped");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 120, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    ClientMsg::Event(Event::Key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::ALT))).write_to(&mut client).unwrap();
    let pidfile = env.dir.join("stopped.pid");
    type_line(&mut client, &format!("echo $$ > {}", pidfile.display()));
    assert!(wait_reading(&mut client, Duration::from_secs(5), || std::fs::read_to_string(&pidfile).is_ok_and(|s| s.ends_with('\n'))), "the second pane did not start: {}", daemon_log(&env));
    let pid = nix::unistd::Pid::from_raw(std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGSTOP).unwrap();

    ClientMsg::Event(Event::Paste("x".repeat(64 * 1024))).write_to(&mut client).unwrap();
    ClientMsg::Event(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT | KeyModifiers::SHIFT))).write_to(&mut client).unwrap();
    type_line(&mut client, "echo LIVE-$((40+2))");
    let live = wait_for(&mut client, "LIVE-42", Duration::from_secs(5));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGCONT).unwrap();
    assert!(live, "the other pane stopped answering: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Reads for `dur`, as a client catching up does; false if the server ended the stream.
fn reads_on(stream: &mut UnixStream, dur: Duration) -> bool {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let deadline = Instant::now() + dur;
    let mut buf = [0u8; 65536];
    while Instant::now() < deadline {
        if let Ok(0) = stream.read(&mut buf) {
            return false;
        }
    }
    true
}

fn cpu_secs(pid: u32) -> f64 {
    let out = Command::new("ps").args(["-o", "time=", "-p", &pid.to_string()]).output().unwrap();
    let t = String::from_utf8_lossy(&out.stdout);
    t.trim().split(':').fold(0.0, |acc, part| acc * 60.0 + part.parse::<f64>().unwrap())
}

fn rss_kib(pid: u32) -> u64 {
    let out = Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

#[test]
fn a_client_that_stops_reading_keeps_its_window_and_the_server_keeps_working() {
    let env = setup_env("stopped-reader");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 200, 60);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    // From here the client reads nothing for 5 s, as a terminal stopped with Ctrl+Z or a Mac asleep.
    let stopped = Instant::now();
    // In the background, so the typed line below does not queue behind it in the shell.
    type_line(&mut client, "seq 1 300000 &");
    std::thread::sleep(Duration::from_secs(1));
    let mark = env.dir.join("mark");
    type_line(&mut client, &format!("echo x > {}", mark.display()));
    let t = Instant::now();
    while !mark.exists() && t.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(mark.exists(), "the server waited on a client that does not read: {}", daemon_log(&env));
    std::thread::sleep(Duration::from_secs(5).saturating_sub(stopped.elapsed()));
    // After the flood ends: printed while seq still runs, the line can scroll away between two frames.
    type_line(&mut client, "wait; echo DO''NE-OK");
    // Catching up on the flood takes as long as the machine is busy; only a drop or a hang reaches the ceiling.
    assert!(wait_for(&mut client, "DONE-OK", Duration::from_secs(60)), "the client was dropped: {}", daemon_log(&env));
    let log = daemon_log(&env);
    assert!(!log.contains(" lost") && !log.contains("client gone"), "{log}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Everything the client reads until nothing more comes for `quiet`, fed into a terminal of its size.
fn settle(stream: &mut UnixStream, term: &mut vt100::Parser, quiet: Duration, limit: Duration) {
    let _ = stream.set_read_timeout(Some(quiet));
    let deadline = Instant::now() + limit;
    let mut buf = [0u8; 65536];
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => panic!("the server ended the stream"),
            Ok(n) => term.process(&buf[..n]),
            Err(_) => return,
        }
    }
}

/// The screen with the top row's HH:MM clock blanked, so two reads a minute apart still compare equal.
fn without_clock(screen: &str) -> String {
    let (top, rest) = screen.split_once('\n').unwrap_or((screen, ""));
    let b = top.as_bytes();
    let at = (2..b.len().saturating_sub(2)).find(|&i| b[i] == b':' && b[i - 2..i].iter().chain(&b[i + 1..i + 3]).all(u8::is_ascii_digit));
    let top = at.map_or(top.to_string(), |i| format!("{}     {}", &top[..i - 2], &top[i + 3..]));
    format!("{top}\n{rest}")
}

#[test]
fn a_client_that_catches_up_shows_the_same_screen_as_a_fresh_one() {
    let env = setup_env("caught-up");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    let mut term = vt100::Parser::new(30, 100, 0);
    settle(&mut client, &mut term, Duration::from_millis(500), Duration::from_secs(5));
    type_line(&mut client, "seq 1 200000; echo FIN-$((40+2))");
    std::thread::sleep(Duration::from_secs(4));
    // Under heavy load the server parses the flood for tens of seconds.
    let t = Instant::now();
    while !term.screen().contents().contains("FIN-42") && t.elapsed() < Duration::from_secs(30) {
        settle(&mut client, &mut term, Duration::from_millis(300), Duration::from_secs(1));
    }
    // The title follows the foreground process, probed once a second through `ps`: `seq` stays on it a while after FIN-42.
    let t = Instant::now();
    while !term.screen().contents().contains("─ sh ─") && t.elapsed() < Duration::from_secs(15) {
        settle(&mut client, &mut term, Duration::from_millis(300), Duration::from_secs(1));
    }
    settle(&mut client, &mut term, Duration::from_millis(500), Duration::from_secs(5));
    let caught_up = term.screen().contents();
    assert!(caught_up.contains("│FIN-42 ") && caught_up.contains("─ sh ─"), "{caught_up}");

    let mut fresh = connect(&env, 100, 30);
    let mut clean = vt100::Parser::new(30, 100, 0);
    settle(&mut fresh, &mut clean, Duration::from_millis(500), Duration::from_secs(5));
    assert_eq!(without_clock(&caught_up), without_clock(&clean.screen().contents()), "the caught-up screen differs from a full paint");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_client_that_stops_reading_does_not_grow_the_server() {
    let env = setup_env("stopped-memory");
    let daemon = spawn_daemon(&env);
    let mut client = connect(&env, 200, 60);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    // Random lines: every cell changes each frame, so a server that kept drawing would queue each one.
    type_line(&mut client, "base64 -b 300 -i /dev/urandom");
    // Scrollback fills while the client still reads, so its growth is not counted.
    assert!(reads_on(&mut client, Duration::from_secs(4)), "dropped while reading");
    let before = rss_kib(daemon.0.id());
    std::thread::sleep(Duration::from_secs(15));
    let grown = rss_kib(daemon.0.id()).saturating_sub(before);
    assert!(reads_on(&mut client, Duration::from_secs(2)), "the client was dropped: {}", daemon_log(&env));
    assert!(grown < 8 << 10, "the server grew by {grown} KiB for a client that did not read");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_frame_held_back_does_not_spin_the_server() {
    let env = setup_env("stopped-spin");
    let daemon = spawn_daemon(&env);
    let mut client = connect(&env, 200, 60);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    // The flood's frames overfill the socket, and the client reads none of them.
    type_line(&mut client, "seq 1 20000; while :; do date; sleep 0.2; done");
    std::thread::sleep(Duration::from_secs(2));
    let pid = daemon.0.id();
    let before = cpu_secs(pid);
    std::thread::sleep(Duration::from_secs(3));
    let used = cpu_secs(pid) - before;
    assert!(reads_on(&mut client, Duration::from_secs(2)), "the client was dropped: {}", daemon_log(&env));
    assert!(used < 0.3, "the server used {used:.2} s of CPU in 3 s holding a frame back");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_client_that_is_gone_is_still_ended() {
    let env = setup_env("gone-client");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    drop(client);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(disconnect_all(&env), "ok\nnobody was connected\n", "{}", daemon_log(&env));

    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Floods the pane and reads nothing for `secs`, so the server has a frame held back when it returns.
/// Markers after it are letters: a frame sends only changed cells, so a digit left in a cell would be skipped.
fn fall_behind(client: &mut UnixStream, secs: u64) {
    type_line(client, "seq 1 300000");
    std::thread::sleep(Duration::from_secs(secs));
}

#[test]
fn a_takeover_does_not_wait_for_the_client_it_replaces() {
    let env = setup_env("takeover-behind");
    let _daemon = spawn_daemon(&env);
    let mut old = connect_remote(&env);
    assert!(has(&read_until(&mut old, ARMED, Duration::from_secs(5)), ARMED), "{}", daemon_log(&env));
    fall_behind(&mut old, 1);
    let t = Instant::now();
    let mut new = connect(&env, 80, 24);
    assert!(wait_for(&mut new, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(t.elapsed() < Duration::from_secs(1), "the new client waited {:?} for the old one", t.elapsed());
    let rest = read_until(&mut old, BYE, Duration::from_secs(5));
    assert!(has(&rest, b"Reattach with `nerd --remote studio 1`") && has(&rest, BYE), "{}", String::from_utf8_lossy(&rest));
    assert!(!reads_on(&mut old, Duration::from_secs(3)), "the old client never saw EOF");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_stop_still_reaches_a_client_that_is_behind() {
    let env = setup_env("stop-behind");
    let mut daemon = spawn_daemon(&env);
    let mut client = UnixStream::connect(&env.socket).unwrap();
    let hello = serde_json::json!({"Hello": {"cwd": env.dir, "cols": 200, "rows": 60, "bye": true}});
    client.write_all(format!("{hello}\n").as_bytes()).unwrap();
    assert!(has(&read_until(&mut client, ARMED, Duration::from_secs(5)), ARMED), "{}", daemon_log(&env));
    fall_behind(&mut client, 1);
    let mut stop = UnixStream::connect(&env.socket).unwrap();
    ClientMsg::Shutdown.write_to(&mut stop).unwrap();
    // A slow reader: the marker is queued behind a full frame when the server stops.
    let marker = b"\x1b_nerd;stopped:--stop\x1b\\";
    let (mut got, mut buf, deadline) = (Vec::new(), [0u8; 4096], Instant::now() + Duration::from_secs(5));
    let _ = client.set_read_timeout(Some(Duration::from_millis(100)));
    while !has(&got, marker) && Instant::now() < deadline {
        match client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(has(&got, marker), "the stop marker was lost: {}", daemon_log(&env));
    assert!(wait_exit(&mut daemon.0, Duration::from_secs(10)).success());
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_failed_update_keeps_a_client_that_is_behind() {
    let env = setup_env("update-fails-behind");
    let exe = env.dir.join("nerd");
    std::fs::copy(env!("CARGO_BIN_EXE_nerd"), &exe).unwrap();
    let _daemon = spawn_daemon_without(&env, &exe, "xterm-256color", true, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    fall_behind(&mut client, 1);
    // The exec finds nothing at the server's own path.
    std::fs::remove_file(&exe).unwrap();
    ClientMsg::Update.write_to(&mut client).unwrap();
    let t = Instant::now();
    while !daemon_log(&env).contains("update failed") && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(daemon_log(&env).contains("update failed"), "{}", daemon_log(&env));
    // The flood ends here: on a busy machine the echo would otherwise wait for every line of it to be drawn.
    key(&mut client, KeyCode::Char('c'), KeyModifiers::CONTROL);
    type_line(&mut client, "echo DO''NE-OK");
    // A lost client never shows it; a loaded one may take long, so the bound only has to outlast a stall.
    let (ok, seen) = wait_text(&mut client, "DONE-OK", Duration::from_secs(30));
    let tail: String = seen.chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
    assert!(ok, "the client was lost; it last saw: {tail:?}\n{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_client_carried_over_with_the_old_timeout_survives_a_long_stop() {
    let env = setup_env("carried-timeout");
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    // As an update from a build that gave the client socket a 3 s write timeout.
    ours.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
    let _procs = adopt_command_pane(&env, &["/bin/sh"], Some(&ours), 0, &[]);
    drop(ours);
    assert!(wait_for(&mut theirs, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    fall_behind(&mut theirs, 5);
    type_line(&mut theirs, "echo DO''NE-OK");
    assert!(wait_for(&mut theirs, "DONE-OK", Duration::from_secs(10)), "the carried client was dropped: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A program in a pane reaches its own server through the pane's NERD_SOCKET, as an agent's tool shell would.
#[test]
fn a_program_inside_a_pane_cannot_stop_update_disconnect_or_attach() {
    let env = setup_env("inside");
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 200, 50);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let nerd = env!("CARGO_BIN_EXE_nerd");
    // What the command wrote, once the pane has echoed its exit status.
    let run = |client: &mut UnixStream, i: usize, line: &str, stream: &str| -> (String, String) {
        type_line(client, &format!("{line} {stream}>\"$HOME/out{i}\"; echo $? >\"$HOME/rc{i}\""));
        let rc = env.dir.join(format!("rc{i}"));
        let t = Instant::now();
        while !std::fs::read_to_string(&rc).is_ok_and(|s| s.ends_with('\n')) {
            assert!(t.elapsed() < Duration::from_secs(30), "{line} did not finish: {}", daemon_log(&env));
            std::thread::sleep(Duration::from_millis(50));
        }
        (std::fs::read_to_string(&rc).unwrap().trim().to_string(), std::fs::read_to_string(env.dir.join(format!("out{i}"))).unwrap_or_default())
    };
    for (i, (flag, what)) in [("--stop", "stop"), ("--update", "update"), ("--disconnect", "disconnect")].into_iter().enumerate() {
        let (code, err) = run(&mut client, i, &format!("'{nerd}' {flag} 1"), "2");
        assert_eq!(err, format!("nerd: refused: {what} from inside a pane\n"), "{flag} exit {code}: {}", daemon_log(&env));
        assert_eq!(code, "1", "{flag} exits non-zero");
    }
    // With no name and no explicit target, the client refuses before reaching any server.
    let (code, err) = run(&mut client, 5, &format!("env -u NERD_SOCKET -u NERD_STATE_DIR '{nerd}' --stop"), "2");
    assert!(err.starts_with("nerd: refused: nerd --stop with no name from inside a pane acts on every server; name one: nerd --stop <server>"), "{err}");
    assert_eq!(code, "1");
    // Nor when the process table comes too late to tell: the pane's marker does.
    let slow = env.dir.join("slow");
    std::fs::create_dir_all(&slow).unwrap();
    std::fs::write(slow.join("ps"), "#!/bin/sh\nexec sleep 8\n").unwrap();
    std::fs::set_permissions(slow.join("ps"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let (code, err) = run(&mut client, 7, &format!("env -u NERD_SOCKET -u NERD_STATE_DIR PATH='{}':\"$PATH\" '{nerd}' --stop", slow.display()), "2");
    assert!(err.starts_with("nerd: refused: nerd --stop with no name from inside a pane"), "exit {code}: {err:?}");
    let (code, err) = run(&mut client, 6, &format!("'{nerd}' --resume 1"), "2");
    assert_eq!(err, "nerd: refused: attach from inside a pane\n", "a pane took the screen");
    assert_eq!(code, "1");

    let log = daemon_log(&env);
    for what in ["stop", "update", "disconnect", "attach"] {
        assert!(log.contains(&format!("WARN  server[{}] refused {what} from pid ", daemon.0.id())), "no log line for {what}: {log}");
    }
    assert!(daemon.0.try_wait().unwrap().is_none(), "the server stopped: {log}");
    assert!(!log.contains("handover:"), "the server updated: {log}");

    // The same command from outside the panes stops it.
    let out = Command::new(nerd)
        .arg("--stop")
        .env("HOME", &env.dir)
        .env("NERD_STATE_DIR", &env.dir)
        .env("NERD_SOCKET", &env.socket)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(wait_exit(&mut daemon.0, Duration::from_secs(10)).success());
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn allow_from_panes_lets_a_pane_stop_the_server() {
    let env = setup_env("inside-allowed");
    std::fs::write(env.dir.join("policy.json"), ALLOW_FROM_PANES).unwrap();
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 200, 50);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    // The switch lifts the no-name refusal too; this HOME has no instances, so nothing is stopped.
    type_line(&mut client, &format!("env -u NERD_SOCKET -u NERD_STATE_DIR '{}' --stop >\"$HOME/out\" 2>&1; echo $? >\"$HOME/rc\"", env!("CARGO_BIN_EXE_nerd")));
    let t = Instant::now();
    while !std::fs::read_to_string(env.dir.join("rc")).is_ok_and(|s| s.ends_with('\n')) {
        assert!(t.elapsed() < Duration::from_secs(10), "the command did not finish: {}", daemon_log(&env));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(std::fs::read_to_string(env.dir.join("out")).unwrap(), "no servers\n");
    assert_eq!(std::fs::read_to_string(env.dir.join("rc")).unwrap(), "0\n");
    type_line(&mut client, &format!("'{}' --stop", env!("CARGO_BIN_EXE_nerd")));
    assert!(wait_exit(&mut daemon.0, Duration::from_secs(10)).success(), "{}", daemon_log(&env));
    assert!(!daemon_log(&env).contains("refused"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// `policy.json` with `allow_from_panes` on, in the server's state folder.
const ALLOW_FROM_PANES: &str = r#"{"version":1,"on":true,"mode":"open","routes":[],"accounts":[],"allow_from_panes":true}"#;

/// Each pane's shell first sources `$HOME/p<pane>.sh`, where `msg <file> <request>…` speaks the message socket.
const MSG_SHELL: &str = r#"#!/bin/sh
msg() {
  out=$1; shift
  for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    { printf '%s\n' '{"Hello":{"protocol":1}}'; printf '%s\n' "$@"; } | /usr/bin/nc -w 1 -U "$NERD_MSOCK" > "$out.tmp"
    grep -q 'still starting' "$out.tmp" || break
    sleep 0.3
  done
  mv "$out.tmp" "$out"
}
[ -f "$HOME/p$NERD_PANE.sh" ] && . "$HOME/p$NERD_PANE.sh"
exec /bin/sh
"#;

/// A server restored with one tab per pane, labelled as given, each running its script; `policy`: policy.json.
fn msg_server(name: &str, labels: &[Option<&str>], scripts: &[&str], policy: Option<&str>) -> (Env, DaemonGuard) {
    use std::os::unix::fs::PermissionsExt as _;
    let env = setup_env(name);
    let shell = env.dir.join("sh");
    std::fs::write(&shell, MSG_SHELL).unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (i, script) in scripts.iter().enumerate() {
        std::fs::write(env.dir.join(format!("p{}.sh", i + 1)), script).unwrap();
    }
    let tabs: Vec<_> = labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let id = i + 1;
            let pane = serde_json::json!({"id": id, "cwd": env.dir, "argv": ["/bin/sh"], "agent_session": null, "label": label, "title": null, "cols": 80, "rows": 24});
            serde_json::json!({"name": null, "layout": {"Pane": id}, "panes": [pane], "focused": id})
        })
        .collect();
    let snap = serde_json::json!({"version": 2, "active_space": 0, "spaces": [{"name": null, "cwd": env.dir, "tabs": tabs, "active_tab": 0}]});
    std::fs::write(env.dir.join("session.json"), snap.to_string()).unwrap();
    if let Some(p) = policy {
        std::fs::write(env.dir.join("policy.json"), p).unwrap();
    }
    let daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &[("SHELL", shell.into_os_string())]);
    (env, daemon)
}

/// The JSON lines a pane's `msg` wrote to `file`, once it holds `needle`.
fn msg_lines(env: &Env, file: &str, needle: &str) -> Vec<serde_json::Value> {
    let path = env.dir.join(file);
    let t = Instant::now();
    while !read(&path).contains(needle) {
        assert!(t.elapsed() < Duration::from_secs(20), "{file} has no {needle:?}: {:?}\n{}", read(&path), daemon_log(env));
        std::thread::sleep(Duration::from_millis(50));
    }
    read(&path).lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// The last record of message `id` in messages.jsonl.
fn msg_record(env: &Env, id: &str) -> serde_json::Value {
    read(&env.dir.join("messages.jsonl")).lines().rev().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| v["id"] == id).unwrap_or_default()
}

#[test]
fn msg_two_panes() {
    let p2 = r#"while ! grep -q sent "$HOME/a.out" 2>/dev/null; do sleep 0.2; done; msg "$HOME/b.out" '{"Inbox":{"all":false}}'"#;
    let (env, mut daemon) = msg_server("msg-two", &[Some("a"), Some("b")], &[r#"msg "$HOME/a.out" '{"Send":{"to":"b","text":"hi there"}}'"#, p2], None);
    let a = msg_lines(&env, "a.out", "sent");
    assert_eq!(a[0], serde_json::json!({"ok": {"protocol": 1, "pane": 1, "name": "a"}}));
    assert_eq!(a[1]["sent"]["state"], "queued");
    let id = a[1]["sent"]["id"].as_str().unwrap();
    let rec = msg_record(&env, id);
    let from = &rec["from"]["pane"];
    assert_eq!((from["name"].clone(), from["pane"].clone(), from["uid"].clone()), (serde_json::json!("a"), serde_json::json!(1), serde_json::json!(unsafe { nix::libc::geteuid() })), "{rec}");
    assert_eq!(rec["to"]["pane"]["pane"], 2);
    let b = msg_lines(&env, "b.out", "messages");
    assert_eq!(b[0]["ok"]["name"], "b");
    assert_eq!((b[1]["messages"][0]["id"].clone(), b[1]["messages"][0]["text"].clone()), (serde_json::json!(id), serde_json::json!("hi there")));
    assert!(wait_reading(&mut connect(&env, 80, 24), Duration::from_secs(5), || msg_record(&env, id)["state"] == "read"), "{}", msg_record(&env, id));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn msg_refusals() {
    let (env, mut daemon) = msg_server("msg-refuse", &[None], &[r#"msg "$HOME/a.out" '{"Send":{"to":"b","text":"hi"}}' '{"Agents":{}}'"#], None);
    let a = msg_lines(&env, "a.out", "refused");
    assert_eq!(a[0], serde_json::json!({"ok": {"protocol": 1, "pane": 1, "name": null}}));
    assert_eq!(a[1], serde_json::json!({"refused": "this pane has no name: the owner names it with Rename pane…"}));
    // This test's own process descends from no pane.
    let mut s = UnixStream::connect(env.dir.join("nerd.msock")).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(b"{\"Hello\":{\"protocol\":1}}\n").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    assert_eq!(out, "{\"error\":\"only panes inside nerd can send\"}\n", "{}", daemon_log(&env));
    stop_and_wait(&env, &mut daemon);
    assert!(!env.dir.join("nerd.msock").exists(), "the socket goes with the server");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn msg_strict() {
    let strict = r#"{"version":1,"on":true,"mode":"strict","routes":[],"accounts":[],"allow_from_panes":false}"#;
    let p1 = r#"msg "$HOME/a.out" '{"Send":{"to":"b","text":"hi"}}' '{"Send":{"to":"b","text":"","ask_route":true}}'"#;
    let (env, mut daemon) = msg_server("msg-strict", &[Some("a"), Some("b")], &[p1], Some(strict));
    let a = msg_lines(&env, "a.out", "held");
    assert_eq!(a[1], serde_json::json!({"refused": "no route a → b, strict mode; may write to: you"}));
    assert_eq!(a[2]["held"]["why"], "asked the owner for a route to b");
    assert_eq!(msg_record(&env, a[2]["held"]["id"].as_str().unwrap())["state"], serde_json::json!({"held": "route_request"}));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn msg_handover() {
    let p2 = r#"while [ ! -f "$HOME/go" ]; do sleep 0.2; done; msg "$HOME/b.out" '{"Inbox":{"all":false}}'"#;
    let (env, _daemon) = msg_server("msg-update", &[Some("a"), Some("b")], &[r#"msg "$HOME/a.out" '{"Send":{"to":"b","text":"kept"}}'"#, p2], None);
    let a = msg_lines(&env, "a.out", "sent");
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    update_and_wait(&env, &mut client);
    std::fs::write(env.dir.join("go"), "").unwrap();
    let mut b = Vec::new();
    assert!(wait_reading(&mut client, Duration::from_secs(20), || read(&env.dir.join("b.out")).contains("messages")), "{}", daemon_log(&env));
    b.extend(read(&env.dir.join("b.out")).lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()));
    assert_eq!(b[1]["messages"][0]["id"], a[1]["sent"]["id"], "the queued message crossed the update: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn msg_held_restart() {
    let ask = r#"{"version":1,"on":true,"mode":"open","routes":[{"from":"a","to":"b","action":"ask","until":null}],"accounts":[],"allow_from_panes":false}"#;
    let p1 = r#"if [ -f "$HOME/a.out" ]; then id=$(sed -n 's/.*"id":"\([0-9A-Z]*\)".*/\1/p' "$HOME/a.out"); msg "$HOME/a2.out" "{\"Show\":{\"id\":\"$id\"}}"; else msg "$HOME/a.out" '{"Send":{"to":"b","text":"wait for it"}}'; fi"#;
    let (env, mut daemon) = msg_server("msg-held", &[Some("a"), Some("b")], &[p1], Some(ask));
    let a = msg_lines(&env, "a.out", "held");
    assert_eq!(a[1]["held"]["why"], "route 1: a → b ask");
    stop_and_wait(&env, &mut daemon);
    let shell = env.dir.join("sh").into_os_string();
    let _daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &[("SHELL", shell)]);
    let shown = msg_lines(&env, "a2.out", "messages");
    assert_eq!((shown[1]["messages"][0]["id"].clone(), shown[1]["messages"][0]["state"].clone()), (a[1]["held"]["id"].clone(), serde_json::json!({"held": "route"})), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn msg_log_no_text() {
    let (env, mut daemon) = msg_server("msg-log", &[Some("a"), Some("b")], &[r#"msg "$HOME/a.out" '{"Send":{"to":"b","text":"SECRET-7Q3 text"}}'"#], None);
    let a = msg_lines(&env, "a.out", "sent");
    let id = a[1]["sent"]["id"].as_str().unwrap();
    stop_and_wait(&env, &mut daemon);
    let log = daemon_log(&env);
    assert!(log.contains(&format!("message {id} a(1,uid ")), "the record is logged: {log}");
    assert!(!log.contains("SECRET-7Q3"), "the text reached the log: {log}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Waits until `file` in the test's folder ends in a newline, and returns its text.
fn msg_file(env: &Env, file: &str, secs: u64) -> String {
    let t = Instant::now();
    loop {
        let text = read(&env.dir.join(file));
        if text.ends_with('\n') {
            return text;
        }
        assert!(t.elapsed() < Duration::from_secs(secs), "{file} did not appear: {text:?}\n{}", daemon_log(env));
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn msg_flood() {
    let bin = env!("CARGO_BIN_EXE_nerd");
    let p1 = format!(
        r#"N='{bin}'; until "$N" agents >/dev/null 2>&1; do sleep 0.3; done
i=0; : > "$HOME/rc.txt"
while [ $i -lt 1000 ]; do i=$((i+1)); "$N" send b "SECRET-FLOOD-$i" >/dev/null 2>&1; echo $? >> "$HOME/rc.txt"; done
echo done > "$HOME/done""#
    );
    let (env, mut daemon) = msg_server("msg_flood", &[Some("a"), Some("b")], &[&p1], None);
    let t = Instant::now();
    msg_file(&env, "done", 240);
    let secs = t.elapsed().as_secs();
    let codes = read(&env.dir.join("rc.txt"));
    let codes: Vec<&str> = codes.lines().collect();
    assert_eq!(codes.len(), 1000, "{}", daemon_log(&env));
    assert!(codes.iter().all(|c| ["0", "3", "1"].contains(c)), "an exit code outside 0, 3 and 1: {codes:?}");
    assert!(codes.contains(&"0"), "the first sends are queued");
    stop_and_wait(&env, &mut daemon);
    let log = daemon_log(&env);
    let lines = log.lines().filter(|l| l.contains(" message ")).count();
    // Held and refused lines are at most one a second each; queued ones are at most 6 a minute (the pair limit).
    let bound = (2 * (secs + 2) + 6 * (secs / 60 + 1)) as usize;
    assert!(lines <= bound, "{lines} message lines in {secs} s (bound {bound}): {log}");
    assert!(!log.contains("SECRET-FLOOD"), "the text reached the log");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn msg_wait_thread() {
    let bin = env!("CARGO_BIN_EXE_nerd");
    let open = r#"{"version":1,"on":true,"mode":"open","routes":[],"accounts":[],"allow_from_panes":false}"#;
    let hub = format!(
        r#"N='{bin}'
while [ ! -f "$HOME/ready.w1" ] || [ ! -f "$HOME/ready.w2" ] || [ ! -f "$HOME/ready.w3" ]; do sleep 0.2; done
until out=$("$N" send all ping 2>&1); do sleep 0.3; done
echo "$out" > "$HOME/sent.txt"
"$N" wait "${{out#sent }}" --thread --count 3 --timeout 20 > "$HOME/w1.txt" 2>&1; echo $? > "$HOME/w1.rc"
"$N" wait "${{out#sent }}" --thread --count 4 --timeout 2 > "$HOME/w2.txt" 2>&1; echo $? > "$HOME/w2.rc""#
    );
    let worker = |k: u8| {
        format!(
            r#"N='{bin}'; until "$N" agents >/dev/null 2>&1; do sleep 0.3; done
touch "$HOME/ready.w{k}"
until id=$("$N" inbox 2>/dev/null | sed -n 's/.*id \([0-9A-Z]\{{26\}}\);.*/\1/p' | head -1); [ -n "$id" ]; do sleep 0.3; done
"$N" send --reply "$id" "ok from w{k}" > "$HOME/r{k}.txt" 2>&1"#
        )
    };
    let (w1, w2, w3) = (worker(1), worker(2), worker(3));
    let (env, mut daemon) = msg_server("msg_wait", &[Some("hub"), Some("w1"), Some("w2"), Some("w3")], &[&hub, &w1, &w2, &w3], Some(open));
    let rc = msg_file(&env, "w1.rc", 60);
    let got = read(&env.dir.join("w1.txt"));
    assert_eq!(rc, "0\n", "{got}\n{}", daemon_log(&env));
    assert_eq!(got.matches("[message from w").count(), 3, "{got}");
    for k in 1..=3 {
        assert!(got.contains(&format!("ok from w{k}")), "{got}");
    }
    assert_eq!(msg_file(&env, "w2.rc", 20), "2\n", "{}", read(&env.dir.join("w2.txt")));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// The new build adopts the broker, so the pid it anchors on comes with the handover.
#[test]
fn after_an_update_a_pane_is_still_refused() {
    let env = setup_env("inside-updated");
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 200, 50);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    ClientMsg::Update.write_to(&mut client).unwrap();
    let t = Instant::now();
    while !daemon_log(&env).contains("carried over") && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(daemon_log(&env).contains("carried over"), "no handover: {}", daemon_log(&env));
    type_line(&mut client, &format!("'{}' --stop 1 2>\"$HOME/err\"; echo $? >\"$HOME/rc\"", env!("CARGO_BIN_EXE_nerd")));
    let t = Instant::now();
    while !std::fs::read_to_string(env.dir.join("rc")).is_ok_and(|s| s.ends_with('\n')) {
        assert!(t.elapsed() < Duration::from_secs(10), "the command did not finish: {}", daemon_log(&env));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(std::fs::read_to_string(env.dir.join("err")).unwrap(), "nerd: refused: stop from inside a pane\n", "{}", daemon_log(&env));
    assert_eq!(std::fs::read_to_string(env.dir.join("rc")).unwrap(), "1\n");
    assert!(daemon.0.try_wait().unwrap().is_none(), "the server stopped: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A pane's program that writes Stop and exits at once is refused whether the server read its ancestors in time or not
/// (the unit test in transport.rs pins the second case).
#[test]
fn a_pane_s_program_that_writes_a_stop_and_exits_at_once_is_refused() {
    let env = setup_env("inside-gone");
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 200, 50);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let send = r#"/usr/bin/perl -MIO::Socket::UNIX -e '$s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die; print $s qq("Shutdown"\n); close $s'"#;
    type_line(&mut client, &format!("{send} '{}'; echo $? >\"$HOME/rc\"", env.socket.display()));
    let t = Instant::now();
    while !std::fs::read_to_string(env.dir.join("rc")).is_ok_and(|s| s.ends_with('\n')) {
        assert!(t.elapsed() < Duration::from_secs(10), "the command did not finish: {}", daemon_log(&env));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(std::fs::read_to_string(env.dir.join("rc")).unwrap(), "0\n", "the frame was sent");
    let t = Instant::now();
    while !daemon_log(&env).contains("refused stop from pid") && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(daemon_log(&env).contains("refused stop from pid"), "{}", daemon_log(&env));
    assert!(daemon.0.try_wait().unwrap().is_none(), "the server stopped: {}", daemon_log(&env));
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// An agent nerd has never heard of, described by a manifest in the plugins folder: hooked after
/// a yes, found in its pane, and back on its own session after the server restarts.
#[test]
fn a_user_manifest_makes_a_new_agent_hooked_detected_and_resumed() {
    let env = setup_env("fakeagent");
    // The hook writes only under nerd's folder for this HOME, so the state root is that folder.
    let root = env.dir.join("Library/Application Support/nerd");
    std::fs::create_dir_all(root.join("plugins/fakeagent")).unwrap();
    std::fs::create_dir_all(env.dir.join(".fakeagent")).unwrap();
    let manifest = serde_json::json!({
        "name": "fakeagent",
        "title": "Fake Agent",
        "agent": {
            "names": ["fakeagent"],
            "config": { "path": "~/.fakeagent/hooks.json", "shape": "nested" },
            "arg": "fakeagent",
            "events": [{ "on": "Start", "do": "idle" }],
            "session": { "field": "sid", "kind": "word" },
            "resume": ["fakeagent", "--again", "{id}"]
        }
    });
    std::fs::write(root.join("plugins/fakeagent/plugin.json"), manifest.to_string()).unwrap();
    let bin = env.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Reports its session through its hook and stays; args.log first, since the test reads it on seeing the screen line.
    let agent = bin.join("fakeagent");
    std::fs::write(&agent, "#!/bin/sh\necho \"$*\" >> \"$HOME/args.log\"\necho \"FAKE-ARGS:$(printf '%s,' \"$@\"):\"\ncmd=$(sed -n 's/.*\"command\": \"\\(.*\\)\"/\\1/p' \"$HOME/.fakeagent/hooks.json\" | sed 's/\\\\//g')\nprintf '{\"sid\":\"fk-42\"}' | eval \"$cmd\"\nwhile :; do sleep 1; done\n").unwrap();
    std::fs::set_permissions(&agent, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let install = |answer: &[u8]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nerd"))
            .arg("--install-hook")
            .env("HOME", &env.dir)
            .env("NERD_STATE_DIR", &root)
            .env_remove("NERD_SOCKET")
            .env_remove("NERD_INSTANCE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(answer).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let asked = install(b"n\n");
    assert!(asked.contains("\nFake Agent  ~/.fakeagent/hooks.json  fakeagent --again <id>\n"), "{asked}");
    assert!(asked.contains("Nothing installed") && !env.dir.join(".fakeagent/hooks.json").exists(), "a no writes nothing: {asked}");
    let garbled = install(b"y\xd0\n");
    assert!(garbled.contains("Nothing installed"), "an answer that is not UTF-8 is a no, not an error: {garbled}");
    let said = install(b"y\n");
    let config = std::fs::read_to_string(env.dir.join(".fakeagent/hooks.json")).unwrap();
    assert!(said.contains("Fake Agent  ") && config.contains("nerd-agent-state.sh' idle fakeagent"), "{said}\n{config}");
    assert!(!install(b"").contains("Install?"), "asked once: an agent already hooked is not asked about again");

    let extra = [("NERD_STATE_DIR", root.clone().into_os_string()), ("PATH", format!("{}:/usr/bin:/bin", bin.display()).into())];
    let mut daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &extra);
    let log = || std::fs::read_to_string(root.join("daemon.log")).unwrap_or_default();
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", log());
    type_line(&mut client, "fakeagent");
    assert!(wait_for(&mut client, "FAKE-ARGS:,:", Duration::from_secs(5)), "the agent did not start: {}", log());
    // the pane's agent and its session, as the saved snapshot holds them
    let saved = || -> Option<(String, String)> {
        let snap: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(root.join("session.json")).ok()?).ok()?;
        let pane = &snap["spaces"][0]["tabs"][0]["panes"][0];
        Some((pane["agent"].as_str()?.to_string(), pane["agent_session"].as_str()?.to_string()))
    };
    let found = Some(("fakeagent".to_string(), "fk-42".to_string()));
    assert!(wait_reading(&mut client, Duration::from_secs(10), || saved() == found), "detected and its session saved: {:?}\n{}", saved(), log());
    let mut s = UnixStream::connect(&env.socket).unwrap();
    ClientMsg::Shutdown.write_to(&mut s).unwrap();
    assert!(wait_exit(&mut daemon.0, Duration::from_secs(10)).success());
    assert_eq!(saved(), found, "and still so after the stop");
    assert!(log().contains("agent manifest loaded: fakeagent"), "{}", log());

    let _daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &extra);
    let mut client = connect(&env, 100, 30);
    // A space already blank on screen goes out as a cursor move, not a character: the needle has none.
    let (seen, screen) = wait_text(&mut client, "FAKE-ARGS:--again,fk-42,:", Duration::from_secs(10));
    let ran = std::fs::read_to_string(env.dir.join("args.log")).unwrap_or_default();
    assert!(seen && ran == "\n--again fk-42\n", "not resumed: the agent ran with {ran:?}\nscreen: {screen:?}\n{}", log());
    assert!(log().contains("pane 1: fakeagent session fk-42 resumed; typed: fakeagent --again fk-42"), "{}", log());
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// The network a plugin may be granted is outbound IP on its ports and name lookups: nerd's own socket, where screens
/// attach and stop is heard, stays out of its reach.
#[test]
fn a_plugin_allowed_the_network_cannot_reach_the_servers_socket() {
    let env = setup_env("plugin-net-unix");
    let data = install_plugin(&env, "netty", serde_json::json!({ "name": "netty", "title": "N", "exec": { "command": "sh", "args": ["plugin.sh"] }, "events": ["command"], "badges": ["tab"], "permissions": { "network": { "hosts": ["example.com"], "ports": [443] } } }));
    let script = "main=\"${NERD_SOCKET%.psock}.sock\"\nif /usr/bin/nc -U \"$main\" < /dev/null; then echo REACHED; else echo refused; fi > \"$NERD_PLUGIN_DATA/probe.tmp\"\nmv \"$NERD_PLUGIN_DATA/probe.tmp\" \"$NERD_PLUGIN_DATA/probe\"\nexec sleep 30\n";
    std::fs::write(env.dir.join("plugins/netty/plugin.sh"), script).unwrap();
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(10), || data.join("probe").exists()), "the plugin never ran: {}", daemon_log(&env));
    assert_eq!(read(&data.join("probe")).trim(), "refused", "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A plugin cannot grow the log at will: refused second connections, their reports, garbage and over-cap messages
/// are each logged at most once a second, however many it opens.
#[test]
fn a_plugin_that_floods_its_socket_cannot_grow_the_log() {
    let env = setup_env("plugin-flood");
    let data = install_plugin(&env, "flood", serde_json::json!({ "name": "flood", "title": "F", "exec": { "command": "sh", "args": ["plugin.sh"] }, "events": ["command"], "badges": ["tab"] }));
    let script = r#"cd "$NERD_PLUGIN_DATA"
c='{"Connect":{"protocol":2,"role":"plugin","plugin":"flood","events":[]}}'
{ printf '%s\n' "$c"; exec sleep 1000; } | /usr/bin/nc -U "$NERD_SOCKET" > /dev/null &
sleep 1
printf '%s\n' "$c" > payload
printf 'garbage\n{"Segment":{"id":"s","text":"%s"}}\n' "$(printf '%0100d' 0)" >> payload
n=0; while [ $n -lt 1000 ]; do printf '{"ReportState":{"pane":1,"state":"working"}}\n'; n=$((n+1)); done >> payload
end=$(( $(date +%s) + 6 ))
while [ $(date +%s) -lt $end ]; do /usr/bin/nc -w 2 -U "$NERD_SOCKET" < payload > /dev/null 2>&1; done
touch done
exec sleep 1000
"#;
    std::fs::write(env.dir.join("plugins/flood/plugin.sh"), script).unwrap();
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(30), || data.join("done").exists()), "the flood never ended: {}", daemon_log(&env));
    let old = std::fs::metadata(env.dir.join("daemon.log.old")).map(|m| m.len()).unwrap_or(0);
    let now = std::fs::metadata(env.dir.join("daemon.log")).map(|m| m.len()).unwrap_or(0);
    assert!(old == 0 && now < 100_000, "the log grew to {now} bytes, {old} rolled over");
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A plugin holding hundreds of idle connections to its socket neither stops the server nor keeps a screen out:
/// past the cap they are refused, and one that never says Connect is closed after the handshake time.
#[test]
fn a_plugin_holding_many_connections_cannot_starve_the_server() {
    let env = setup_env("plugin-hold");
    let data = install_plugin(&env, "holder", serde_json::json!({ "name": "holder", "title": "H", "exec": { "command": "sh", "args": ["plugin.sh"] }, "events": ["command"], "badges": ["tab"] }));
    let script = "cd \"$NERD_PLUGIN_DATA\"\ni=0\nwhile [ $i -lt 300 ]; do ( sleep 60 | /usr/bin/nc -U \"$NERD_SOCKET\" > /dev/null 2>&1 ) & i=$((i+1)); done\ntouch held\nexec sleep 60\n";
    std::fs::write(env.dir.join("plugins/holder/plugin.sh"), script).unwrap();
    // Another plugin, started alongside: it must still get its connection.
    let mut good = test_plugin("good", &["command"], &["command"], "ping");
    good["badges"] = serde_json::json!(["tab"]);
    install_plugin(&env, "good", good);
    let daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(20), || data.join("held").exists() && daemon_log(&env).contains("already holds")), "{}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(15), || daemon_log(&env).contains("plugin good: connected")), "another plugin is locked out: {}", daemon_log(&env));
    let mut second = connect(&env, 100, 30);
    assert!(wait_for(&mut second, "spaces", Duration::from_secs(5)), "a screen still attaches: {}", daemon_log(&env));
    let threads = Command::new("ps").args(["-M", "-p", &daemon.0.id().to_string()]).output().unwrap();
    let threads = String::from_utf8_lossy(&threads.stdout).lines().count().saturating_sub(1);
    assert!(threads < 60, "{threads} threads for 300 held connections");
    assert!(!daemon_log(&env).contains("panic"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A plugin that keeps two hundred sockets reconnecting does not keep another plugin, started after it, out.
#[test]
fn a_plugin_reconnecting_in_a_loop_does_not_lock_another_out() {
    let env = setup_env("plugin-spin");
    install_plugin(&env, "spin", serde_json::json!({ "name": "spin", "title": "S", "exec": { "command": "sh", "args": ["plugin.sh"] }, "events": ["command"], "badges": ["tab"] }));
    let script = r#"exec /usr/bin/perl -MIO::Socket::UNIX -MIO::Select -e '
$SIG{PIPE} = "IGNORE";
my $p = $ENV{NERD_SOCKET};
my $c = IO::Socket::UNIX->new(Peer => $p) or die;
print $c qq({"Connect":{"protocol":2,"role":"plugin","plugin":"spin","events":[]}}\n); $c->flush;
my $sel = IO::Select->new; my $end = time + 60;
while (time < $end) {
  while ($sel->count < 200) { my $s = IO::Socket::UNIX->new(Peer => $p) or last; $sel->add($s); }
  for my $s ($sel->can_read(0.01)) { my $b; if (!sysread($s, $b, 4096)) { $sel->remove($s); close $s; } }
}'
"#;
    std::fs::write(env.dir.join("plugins/spin/plugin.sh"), script).unwrap();
    let (name, _) = install_template(&env, "segment");
    let p = env.dir.join("plugins").join(&name).join("plugin.sh");
    let late = std::fs::read_to_string(&p).unwrap().replacen("set -eu\n", "set -eu\nsleep 3\n", 1);
    std::fs::write(&p, late).unwrap();
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let connected = format!("plugin {name}: connected");
    assert!(wait_reading(&mut client, Duration::from_secs(25), || daemon_log(&env).contains(&connected)), "locked out: {}", daemon_log(&env));
    assert!(!daemon_log(&env).lines().any(|l| l.contains(&format!("plugin {name}: ")) && l.contains("disabled until")), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A peer that drips its Connect a byte at a time is closed at the handshake deadline all the same.
#[test]
fn a_connect_dripped_a_byte_at_a_time_is_cut_off() {
    let env = setup_env("plugin-drip");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let mut drip = UnixStream::connect(env.dir.join("nerd.psock")).unwrap();
    let t = Instant::now();
    // Each byte arrives well inside the handshake time; together they never finish a line.
    while t.elapsed() < Duration::from_secs(15) {
        if drip.write_all(b"x").is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(t.elapsed() < Duration::from_secs(9), "still open after {:?}", t.elapsed());
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A connection to the plugin socket that never says Connect is closed once the handshake time is up.
#[test]
fn a_silent_connection_to_the_plugin_socket_is_closed() {
    let env = setup_env("plugin-silent");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let mut idle = UnixStream::connect(env.dir.join("nerd.psock")).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
    let t = Instant::now();
    let mut buf = [0u8; 256];
    let _ = std::io::Read::read(&mut idle, &mut buf);
    assert!(t.elapsed() > Duration::from_secs(3) && t.elapsed() < Duration::from_secs(9), "closed after {:?}", t.elapsed());
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A server whose plugin socket did not bind starts no plugin: it would hand it a path no one here answers.
#[test]
fn without_its_own_plugin_socket_the_server_starts_no_plugin() {
    let env = setup_env("plugin-unbound");
    let data = install_plugin(&env, "badger", serde_json::json!({ "name": "badger", "title": "B", "exec": { "command": "sh", "args": ["plugin.sh"] }, "events": ["command"], "badges": ["tab"] }));
    std::fs::write(env.dir.join("plugins/badger/plugin.sh"), "touch \"$NERD_PLUGIN_DATA/ran\"\nexec sleep 30\n").unwrap();
    // A folder that is not empty where the plugin socket goes: the bind fails, the server still starts.
    std::fs::create_dir_all(env.dir.join("nerd.psock/held")).unwrap();
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(!wait_reading(&mut client, Duration::from_secs(3), || data.join("ran").exists()), "a plugin started: {}", daemon_log(&env));
    let log = daemon_log(&env);
    assert!(log.contains("plugin socket failed") && log.contains("plugin badger not started: this server's plugin socket did not bind"), "{log}");
    stop_and_wait(&env, &mut daemon);
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A plugin from tests/fixtures/plugins in this server's plugins folder; returns its data folder.
fn install_plugin(env: &Env, name: &str, manifest: serde_json::Value) -> PathBuf {
    let dir = env.dir.join("plugins").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/plugins/plugin.sh"), dir.join("plugin.sh")).unwrap();
    env.dir.join("plugin-data").join(name)
}

/// `declared`: what the manifest allows; `subscribed`: what the script asks for on Connect.
fn test_plugin(name: &str, declared: &[&str], subscribed: &[&str], command: &str) -> serde_json::Value {
    let args: Vec<&str> = std::iter::once("plugin.sh").chain(subscribed.iter().copied()).collect();
    serde_json::json!({
        "name": name,
        "title": name,
        "exec": { "command": "sh", "args": args },
        "commands": [{ "id": command, "title": format!("Run {command}"), "where": "global" }],
        "events": declared
    })
}

fn key(w: &mut impl Write, code: KeyCode, m: KeyModifiers) {
    ClientMsg::Event(Event::Key(KeyEvent::new(code, m))).write_to(w).unwrap();
}

/// ⌥+M opens the global menu; up from its first item wraps past Stop, Disconnect and Detach to the plugin group's last item.
fn run_last_menu_item(w: &mut impl Write) {
    key(w, KeyCode::Char('m'), KeyModifiers::ALT);
    for _ in 0..4 {
        key(w, KeyCode::Up, KeyModifiers::NONE);
    }
    key(w, KeyCode::Enter, KeyModifiers::NONE);
}

fn read(p: &std::path::Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

fn plugin_pid(data: &std::path::Path) -> Option<i32> {
    read(&data.join("pid")).trim().parse().ok()
}

/// Nothing left in the plugin's process group: it was its session's leader.
fn group_gone(pid: i32) -> bool {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), None).is_err()
}

/// The first start with the file keeps what was there; a folder put in by hand later waits across a restart.
#[test]
fn a_plugin_folder_put_in_by_hand_waits_across_a_restart() {
    let env = setup_env("plugin-admitted");
    install_plugin(&env, "kept", test_plugin("kept", &["command"], &["command"], "ping"));
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert_eq!(read(&env.dir.join("plugins-admitted.json")), "[\"kept\"]\n", "{}", daemon_log(&env));
    assert_eq!(daemon_log(&env).matches("plugins-admitted.json is missing: every folder in plugins/ is let in").count(), 1, "{}", daemon_log(&env));
    stop_and_wait(&env, &mut daemon);

    install_plugin(&env, "planted", test_plugin("planted", &["command"], &["command"], "pong"));
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let log = daemon_log(&env);
    assert_eq!(log.matches("agent manifest loaded: kept").count(), 2, "{log}");
    assert!(log.contains("plugin planted waits for Reload plugins") && !log.contains("agent manifest loaded: planted"), "{log}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn plugins_start_after_an_update_from_a_broker_too_old_to_launch_them() {
    let env = setup_env("plugin-old-broker");
    let mut m = test_plugin("slot", &["command"], &["command"], "ping");
    m["badges"] = serde_json::json!(["tab"]);
    let data = install_plugin(&env, "slot", m);
    let (_daemon, _broker) = adopt_command_pane(&env, &["/bin/sh"], None, 0, &[]);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    let connected = || daemon_log(&env).matches("plugin slot: connected").count();
    assert!(wait_reading(&mut client, Duration::from_secs(15), || connected() == 1), "the slot plugin did not start: {}", daemon_log(&env));
    assert!(!daemon_log(&env).contains("restart the server"), "{}", daemon_log(&env));
    assert!(!env.dir.join("s.xsock").exists() && !std::fs::read_dir(&env.dir).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "xsock")), "the one-time socket is gone");
    assert_eq!(saved_panes(&env), Some(1), "the helper is no pane");

    run_last_menu_item(&mut client);
    let heard = || read(&data.join("events.log")).matches("\"id\":\"ping\"").count();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || heard() == 1), "the command did not arrive: {}", daemon_log(&env));

    // The next update starts another broker, and the plugin again under it.
    let first = plugin_pid(&data).unwrap();
    update_and_wait(&env, &mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(5), || group_gone(first)), "the plugin outlived the update");
    assert!(wait_reading(&mut client, Duration::from_secs(15), || connected() == 2), "not started again: {}", daemon_log(&env));

    // Its broker dying is said.
    let now = renewed(&env, &mut client, 2);
    let orphan = plugin_pid(&data).unwrap();
    assert_eq!(parent(orphan), now, "{}", daemon_log(&env));
    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(now), nix::sys::signal::Signal::SIGKILL);
    let said = [format!("broker pid {now} ended"), "plugin slot: ended with its broker".into()];
    assert!(wait_reading(&mut client, Duration::from_secs(5), || said.iter().all(|l| daemon_log(&env).contains(l))), "{}", daemon_log(&env));
    // A broker killed outright stops nothing: the test cleans up after it.
    let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(orphan), nix::sys::signal::Signal::SIGKILL);
    assert_eq!(saved_panes(&env), Some(1));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_starts_on_its_menu_command_hears_it_and_starts_again_after_an_update() {
    let env = setup_env("plugin-lazy");
    let data = install_plugin(&env, "lazy", test_plugin("lazy", &["command"], &["command"], "ping"));
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(!wait_reading(&mut client, Duration::from_secs(1), || data.join("pid").exists()), "started before its first use");

    run_last_menu_item(&mut client);
    let heard = || read(&data.join("events.log")).matches("\"id\":\"ping\"").count();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || heard() == 1), "the command did not arrive: {:?}\n{}", read(&data.join("events.log")), daemon_log(&env));
    assert!(read(&data.join("events.log")).starts_with("{\"event\":\"connected\",\"protocol\":2}\n"));
    assert!(daemon_log(&env).contains("plugin lazy: connected, events command"), "{}", daemon_log(&env));
    let first = plugin_pid(&data).unwrap();

    update_and_wait(&env, &mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(3), || group_gone(first)), "the plugin outlived the build that started it");
    run_last_menu_item(&mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(10), || heard() == 2), "not started again after the update: {}", daemon_log(&env));
    assert_ne!(plugin_pid(&data), Some(first));
    assert!(!daemon_log(&env).contains("exited on its own"), "an exit during a handover counted as a crash: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_hears_only_what_it_subscribed_to_cannot_leave_its_sandbox_and_dies_with_the_server() {
    let env = setup_env("plugin-probe");
    let data = install_plugin(&env, "probe", test_plugin("probe", &["command", "pane_opened"], &["command"], "probe"));
    let manifest = read(&env.dir.join("plugins/probe/plugin.json"));
    // HOME apart from the state root, so its key folder is refused on its own account; allow_from_panes on, which must not reach a plugin.
    let home = std::path::PathBuf::from(format!("{}-home", env.dir.display()));
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_test"), "secret").unwrap();
    std::fs::create_dir_all(home.join(".local/share/fish")).unwrap();
    let _gone = Gone(vec![env.dir.clone(), home.clone()]);
    std::fs::write(home.join(".local/share/fish/fish_history"), "- cmd: secret").unwrap();
    std::fs::write(home.join(".zsh_history.new"), "secret").unwrap();
    std::fs::create_dir_all(home.join("dotfiles")).unwrap();
    std::fs::write(home.join("dotfiles/fish_history"), "- cmd: secret").unwrap();
    std::os::unix::fs::symlink(home.join("dotfiles/fish_history"), home.join(".local/share/fish/linked_history")).unwrap();
    // How MySQL turns its history off: /dev/null must stay readable and writable.
    std::os::unix::fs::symlink("/dev/null", home.join(".mysql_history")).unwrap();
    std::fs::write(home.join(".zshrc"), "").unwrap();
    std::fs::create_dir_all(home.join("Library/Application Support/nerd")).unwrap();
    std::fs::write(home.join("Library/Application Support/nerd/update-check"), "off\n").unwrap();
    std::fs::write(env.dir.join("policy.json"), ALLOW_FROM_PANES).unwrap();
    std::fs::create_dir_all(env.dir.join("plugin-data/other")).unwrap();
    std::fs::write(env.dir.join("plugin-data/other/secret"), "secret").unwrap();
    let extra = [("HOME", home.clone().into_os_string())];
    let mut daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &extra);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    // pane_opened is declared, so the first pane starts it; it did not subscribe, so it never hears one.
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("plugin probe: connected")), "{}", daemon_log(&env));
    run_last_menu_item(&mut client);
    let results = data.join("results.log");
    assert!(wait_reading(&mut client, Duration::from_secs(20), || read(&results).contains("done") && data.join("detached.out").exists()), "{:?}\n{}", read(&results), daemon_log(&env));
    let events = read(&data.join("events.log"));
    assert!(events.contains("\"id\":\"probe\"") && !events.contains("pane_opened"), "{events}");

    let rc = |what: &str| read(&results).lines().find_map(|l| l.strip_prefix(&format!("{what} "))?.parse::<i32>().ok());
    for what in ["open", "launchctl", "osascript"] {
        assert!(read(&results).lines().any(|l| l == format!("{what} refused")), "{what} was not refused at exec: {}", read(&results));
    }
    for what in ["tcp", "main-socket", "write-manifest", "write-outside", "read-ssh", "read-fish", "read-zsh-new", "read-link", "read-session", "list-root", "read-other"] {
        assert!(rc(what).is_some_and(|r| r != 0), "{what} went through: {}", read(&results));
    }
    for what in ["write-data", "read-own", "read-home"] {
        assert_eq!(rc(what), Some(0), "{what}: {}", read(&results));
    }
    assert_eq!(read(&data.join("fd3")), "closed\n", "it inherited the broker's socket");
    assert_eq!(read(&env.dir.join("plugins/probe/plugin.json")), manifest);
    assert!(!env.dir.join("outside").exists());
    assert!(daemon_log(&env).contains("plugin probe: report for pane 1 refused"), "a pane without its agent: {}", daemon_log(&env));
    assert_eq!(read(&data.join("again.out")), "refused: plugin \"probe\" is already connected\n", "a second Connect, answered and closed");
    // Its detached grandchild: only Connect on the plugin socket, and the main socket out of reach.
    assert_eq!(read(&data.join("shutdown.out")), "refused: the plugin socket serves only Connect\n");
    assert_eq!(read(&data.join("hello.out")), "refused: the plugin socket serves only Connect\n");
    assert_ne!(read(&data.join("detached.out")).trim(), "0", "reached the main socket");
    assert!(daemon.0.try_wait().unwrap().is_none(), "the server stopped: {}", daemon_log(&env));
    assert!(!daemon_log(&env).contains("attached: 80x24"), "a screen was attached: {}", daemon_log(&env));

    let pid = plugin_pid(&data).unwrap();
    let sleeper: i32 = read(&data.join("sleeper")).trim().parse().unwrap();
    stop_and_wait(&env, &mut daemon);
    let t = Instant::now();
    while !(group_gone(pid) && gone(sleeper)) && t.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(group_gone(pid) && gone(sleeper), "a plugin process outlived the server");
}

/// Removes its folders when the test ends, failed or not.
struct Gone(Vec<PathBuf>);

impl Drop for Gone {
    fn drop(&mut self) {
        for d in &self.0 {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn gone(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err()
}

/// Waits for the n-th counted crash of `name`, reading the client.
fn wait_crash(env: &Env, client: &mut UnixStream, name: &str, n: usize) {
    let line = format!("plugin {name}: crash {n} of 5 within 180 s");
    assert!(wait_reading(client, Duration::from_secs(10), || daemon_log(env).contains(&line)), "no {line:?}: {}", daemon_log(env));
}

#[test]
fn a_plugin_that_connects_and_then_dies_is_counted_and_its_children_go_with_it() {
    let env = setup_env("pl-exit");
    let mut m = test_plugin("quits", &["command"], &[], "go");
    m["exec"]["args"] = serde_json::json!(["plugin.sh", "exit-after-connect"]);
    let data = install_plugin(&env, "quits", m);
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    for n in 1..=5 {
        run_last_menu_item(&mut client);
        wait_crash(&env, &mut client, "quits", n);
        let sleeper: i32 = read(&data.join("sleeper")).trim().parse().unwrap();
        assert!(wait_reading(&mut client, Duration::from_secs(3), || gone(sleeper)), "its child outlived it");
    }
    assert_eq!(daemon_log(&env).matches("plugin quits: connected").count(), 5, "{}", daemon_log(&env));
    assert!(daemon_log(&env).lines().any(|l| l.contains("ERROR") && l.contains("plugin quits: 5 crashes within 180 s, disabled until Reload plugins and agents")), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_whose_connection_dies_before_it_exits_is_counted() {
    let env = setup_env("pl-drop");
    let mut m = test_plugin("drops", &["command"], &[], "go");
    m["exec"]["args"] = serde_json::json!(["plugin.sh", "drop-then-exit"]);
    install_plugin(&env, "drops", m);
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    for n in 1..=5 {
        run_last_menu_item(&mut client);
        wait_crash(&env, &mut client, "drops", n);
    }
    assert_eq!(daemon_log(&env).matches("plugin drops: connected").count(), 5, "{}", daemon_log(&env));
    assert!(daemon_log(&env).lines().any(|l| l.contains("ERROR") && l.contains("plugin drops: 5 crashes within 180 s, disabled until Reload plugins and agents")), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_that_never_connects_is_stopped_after_twenty_seconds_and_counted() {
    let env = setup_env("pl-mute");
    let mut m = test_plugin("mute", &["command"], &[], "go");
    m["exec"]["args"] = serde_json::json!(["plugin.sh", "never-connect"]);
    let data = install_plugin(&env, "mute", m);
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    run_last_menu_item(&mut client);
    let t = Instant::now();
    assert!(!wait_reading(&mut client, Duration::from_secs(15), || daemon_log(&env).contains("plugin mute: crash")), "stopped before its 20 s");
    assert!(wait_reading(&mut client, Duration::from_secs(30), || daemon_log(&env).contains("plugin mute: crash 1 of 5 within 180 s")), "not stopped: {}", daemon_log(&env));
    assert!(t.elapsed() >= Duration::from_secs(19), "stopped before its 20 s");
    assert!(daemon_log(&env).contains("plugin mute: no Connect within 20 s, stopped"), "{}", daemon_log(&env));
    let pid = plugin_pid(&data).unwrap();
    assert!(wait_reading(&mut client, Duration::from_secs(3), || group_gone(pid)), "still running");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_that_keeps_crashing_is_turned_off() {
    let env = setup_env("plugin-crash");
    let mut m = test_plugin("crash", &["command"], &[], "boom");
    m["exec"] = serde_json::json!({ "command": "sh", "args": ["-c", "exit 3"] });
    install_plugin(&env, "crash", m);
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    for n in 1..=5 {
        run_last_menu_item(&mut client);
        wait_crash(&env, &mut client, "crash", n);
    }
    assert!(daemon_log(&env).lines().any(|l| l.contains("ERROR") && l.contains("plugin crash: 5 crashes within 180 s, disabled until Reload plugins and agents")), "{}", daemon_log(&env));
    // The last crash's notice goes in a frame of its own first: a card drawn over one just like it would
    // send only the cells that differ.
    key(&mut client, KeyCode::Esc, KeyModifiers::NONE);
    let _ = wait_reading(&mut client, Duration::from_millis(500), || false);
    run_last_menu_item(&mut client);
    // The notice card: a gap between words may arrive as a cursor move, so the needle has none.
    let (ok, seen) = wait_text(&mut client, "crashes;Reload", Duration::from_secs(5));
    assert!(ok, "{seen}\n{}", daemon_log(&env));
    assert_eq!(daemon_log(&env).matches("plugin crash started: runs /bin/sh, network none").count(), 5, "started again while off");
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Through its proxy the wrapper is the plugin's parent: a stop still reaches the plugin, and the server hears it end.
#[test]
fn a_plugin_behind_its_proxy_is_stopped_like_any_other() {
    for net in [serde_json::json!(false), serde_json::json!({ "hosts": ["wttr.in"], "ports": [443] })] {
        let env = setup_env("plugin-proxy-stop");
        let mut m = test_plugin("netstay", &["command"], &["command"], "go");
        m["permissions"] = serde_json::json!({ "network": net });
        install_plugin(&env, "netstay", m);
        let _daemon = spawn_daemon(&env);
        let mut client = connect(&env, 100, 30);
        assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
        run_last_menu_item(&mut client);
        assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("plugin netstay: connected")), "{}", daemon_log(&env));
        let off = Command::new(env!("CARGO_BIN_EXE_nerd")).args(["--plugin-off", "netstay"]).env("HOME", &env.dir).env("NERD_STATE_DIR", &env.dir).env("NERD_SOCKET", &env.socket).output().unwrap();
        assert!(off.status.success(), "{}", String::from_utf8_lossy(&off.stderr));
        assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("plugin netstay: stopped")), "{net}: {}", daemon_log(&env));
        let _ = std::fs::remove_dir_all(&env.dir);
    }
}

/// A new commit under an unchanged manifest (re-added within one poll, or only its code updated) stops the old code.
#[test]
fn a_plugin_whose_commit_changed_under_the_same_manifest_is_stopped() {
    let env = setup_env("plugin-new-commit");
    install_plugin(&env, "pinned", test_plugin("pinned", &["command"], &["command"], "go"));
    let lock = |c: char| std::fs::write(env.dir.join("plugins.lock"), serde_json::json!([{ "name": "pinned", "source": "/x", "tag": null, "commit": c.to_string().repeat(40) }]).to_string()).unwrap();
    lock('a');
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    run_last_menu_item(&mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("plugin pinned: connected")), "{}", daemon_log(&env));
    // A later mtime than the server saw at start, whatever the file system's clock grain.
    std::thread::sleep(Duration::from_millis(1100));
    lock('b');
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("plugin pinned: stopped")), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// What a claim of role `plugin` from this test process is answered with.
fn claim(env: &Env, role: &str, plugin: &str) -> String {
    claim_at(&env.socket.with_extension("psock"), role, plugin)
}

fn claim_at(socket: &std::path::Path, role: &str, plugin: &str) -> String {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    ClientMsg::Connect { protocol: 2, role: role.into(), plugin: Some(plugin.into()), events: vec!["command".into()] }.write_to(&mut s).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn a_plugin_claim_from_a_process_nerd_did_not_launch_is_refused() {
    let env = setup_env("plugin-claim");
    let data = install_plugin(&env, "lazy", test_plugin("lazy", &["command"], &["command"], "ping"));
    let _daemon = spawn_daemon(&env);
    assert_eq!(claim(&env, "plugin", "lazy"), "refused: plugin \"lazy\" was not started by this server\n");
    assert_eq!(claim(&env, "control", "lazy"), "refused: role \"control\" is not served\n");
    assert_eq!(claim_at(&env.socket, "plugin", "lazy"), "refused: a plugin connects on the plugin socket\n", "not on the main socket");
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    run_last_menu_item(&mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(10), || read(&data.join("events.log")).contains("ping")), "{}", daemon_log(&env));
    assert_eq!(claim(&env, "plugin", "lazy"), "refused: plugin \"lazy\" was not started by this server\n", "while the real one runs");
    assert!(daemon_log(&env).lines().any(|l| l.contains("WARN") && l.contains("refused a plugin claim from pid")), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_reports_the_state_of_a_pane_running_its_own_agent() {
    let env = setup_env("plugin-report");
    let mut m = test_plugin("fakeagent", &["agent_state"], &["agent_state"], "x");
    m["agent"] = serde_json::json!({ "names": ["fakeagent"] });
    m["commands"] = serde_json::json!([]);
    let data = install_plugin(&env, "fakeagent", m);
    let bin = env.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("fakeagent"), "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
    std::os::unix::fs::PermissionsExt::set_mode(&mut std::fs::metadata(bin.join("fakeagent")).unwrap().permissions(), 0o755);
    Command::new("chmod").arg("755").arg(bin.join("fakeagent")).status().unwrap();
    let path = [("PATH", format!("{}:/usr/bin:/bin", bin.display()).into())];
    let _daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &path);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    type_line(&mut client, "fakeagent");
    let state = || read(&env.dir.join("agents/1")).trim().to_string();
    let heard = || read(&data.join("events.log"));
    assert!(wait_reading(&mut client, Duration::from_secs(45), || state() == "working"), "state {:?}; heard {:?}\n{}", state(), heard(), daemon_log(&env));
    // events.log and stale.out are written by the plugin's own processes, which can run behind the server's log.
    assert!(wait_reading(&mut client, Duration::from_secs(5), || heard().contains("\"event\":\"agent_state\",\"pane\":1,\"agent\":\"fakeagent\"")), "heard {:?}\n{}", heard(), daemon_log(&env));
    assert!(!daemon_log(&env).contains("report for pane 1 refused"), "{}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(5), || daemon_log(&env).contains("plugin fakeagent: report for pane 1 dropped: not from its current connection")), "{}", daemon_log(&env));
    let stale = || read(&data.join("stale.out"));
    assert!(wait_reading(&mut client, Duration::from_secs(5), || stale() == "refused: plugin \"fakeagent\" is already connected\n"), "stale {:?}\n{}", stale(), daemon_log(&env));
    assert_eq!(state(), "working", "a report from a connection that is not the current one was taken");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn the_plugin_template_connects_hears_panes_and_answers_its_command() {
    let env = setup_env("pl-tpl");
    let dir = env.dir.join("plugins/hello");
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["plugin.json", "plugin.sh"] {
        std::fs::copy(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/plugin").join(f), dir.join(f)).unwrap();
    }
    let log = env.dir.join("plugin-data/hello/events.log");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(10), || read(&log).contains("\"event\":\"pane_opened\",\"pane\":1")), "{:?}\n{}", read(&log), daemon_log(&env));
    run_last_menu_item(&mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(10), || read(&log).contains("hello, said hello")), "{:?}\n{}", read(&log), daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A broker that answers every spawn `ms` late, to a server that waits 5 s for it.
fn slow_broker(env: &Env, ms: u64, extra: &[(&str, std::ffi::OsString)]) -> DaemonGuard {
    let mut vars = vec![("NERD_BROKER_DELAY_MS", std::ffi::OsString::from(ms.to_string())), ("NERD_BROKER_WAIT_MS", "5000".into())];
    vars.extend(extra.iter().cloned());
    spawn_daemon_in(env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &vars)
}

/// Right after a login `ps` hung, and the broker started a plugin 54 s after it was asked to.
#[test]
fn a_hanging_ps_holds_back_neither_a_pane_nor_a_plugin() {
    let env = setup_env("ps-hangs");
    let data = install_plugin(&env, "quick", test_plugin("quick", &["command"], &["command"], "go"));
    let bin = env.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let asked = env.dir.join("ps-asked");
    std::fs::write(bin.join("ps"), format!("#!/bin/sh\necho >> {asked:?}\nexec sleep 60\n")).unwrap();
    std::fs::set_permissions(bin.join("ps"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let daemon = spawn_daemon_in(&env, env!("CARGO_BIN_EXE_nerd").as_ref(), "xterm-256color", true, &[], &[("PATH", path.into())]);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    assert!(wait_reading(&mut client, Duration::from_secs(10), || asked.exists()), "ps was not asked for: {}", daemon_log(&env));
    let children = |of: &str, what: &str| {
        let found = Command::new("pgrep").args(["-P", of, "-f", what]).output().unwrap();
        String::from_utf8_lossy(&found.stdout).split_whitespace().map(str::to_string).collect::<Vec<_>>()
    };
    let broker = children(&daemon.0.id().to_string(), "[-]-broker$").pop().expect("no broker");
    let shells = children(&broker, "/sh -l$").len();
    key(&mut client, KeyCode::Char('c'), KeyModifiers::ALT);
    assert!(wait_reading(&mut client, Duration::from_secs(15), || children(&broker, "/sh -l$").len() > shells), "no new pane: {}", daemon_log(&env));
    run_last_menu_item(&mut client);
    assert!(wait_reading(&mut client, Duration::from_secs(15), || daemon_log(&env).contains("plugin quick: connected")), "no plugin: {}", daemon_log(&env));
    // The server gives up on an answer after 5 s and asks again: still one `ps`, not a pile of them.
    wait_reading(&mut client, Duration::from_secs(7), || false);
    assert_eq!(read(&asked).lines().count(), 1, "asked again while one hangs");
    let hung = children(&broker, "^sleep 60$");
    drop(daemon);
    for ps in hung {
        let _ = Command::new("kill").arg(ps).status();
    }
    if let Some(pid) = plugin_pid(&data) {
        assert!(wait_reading(&mut client, Duration::from_secs(3), || group_gone(pid)), "still running");
    }
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_slow_broker_does_not_stall_the_server_and_early_keys_reach_the_shell() {
    let env = setup_env("slow-spawn");
    let _daemon = slow_broker(&env, 4000, &[]);
    let t = Instant::now();
    // Its attach asks for the first pane, which the broker answers 4 s later.
    let mut first = connect(&env, 80, 24);
    assert!(wait_for(&mut first, "spaces", Duration::from_secs(2)), "no frame: {}", daemon_log(&env));
    let mut second = connect(&env, 80, 24);
    assert!(wait_for(&mut second, "spaces", Duration::from_secs(2)), "no frame: {}", daemon_log(&env));
    assert!(t.elapsed() < Duration::from_secs(3), "the server waited on the broker: {:?}", t.elapsed());
    type_line(&mut second, "echo EARLY-$((6*7))");
    assert!(wait_for(&mut second, "EARLY-42", Duration::from_secs(10)), "the early keys were lost: {}", daemon_log(&env));
    assert!(t.elapsed() >= Duration::from_secs(4), "answered before the broker did: {:?}", t.elapsed());
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_restore_with_a_slow_broker_attaches_every_pane() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = setup_env("slow-restore");
    let shell = env.dir.join("sh");
    std::fs::write(&shell, "#!/bin/sh\necho READY-$NERD_PANE\nexec /bin/sh\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let pane = |id: u64| serde_json::json!({"id": id, "cwd": env.dir, "argv": ["/bin/sh"], "agent_session": null, "title": null, "cols": 80, "rows": 24});
    let tabs: Vec<_> = (1..=3).map(|id| serde_json::json!({"name": null, "layout": {"Pane": id}, "panes": [pane(id)], "focused": id})).collect();
    let snap = serde_json::json!({"version": 2, "active_space": 0, "spaces": [{"name": null, "cwd": env.dir, "tabs": tabs, "active_tab": 2}]});
    std::fs::write(env.dir.join("session.json"), snap.to_string()).unwrap();
    // 3 x 2 s is past one 5 s wait: only a wait that starts over at each answer lets the last pane through.
    let mut daemon = slow_broker(&env, 2000, &[("SHELL", shell.into())]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "READY-3", Duration::from_secs(12)), "the last pane never attached: {}", daemon_log(&env));
    stop_and_wait(&env, &mut daemon);
    for id in 1..=3 {
        let text = std::fs::read_to_string(screens_dir(&env).join(format!("{id}.txt"))).unwrap_or_default();
        assert!(text.contains(&format!("READY-{id}")), "pane {id} was not attached: {text:?}\n{}", daemon_log(&env));
    }
    assert!(!daemon_log(&env).contains("failed to launch"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn an_update_while_a_pane_is_starting_carries_it_over_whole() {
    let env = setup_env("slow-update");
    let _daemon = slow_broker(&env, 2000, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(2)), "no frame: {}", daemon_log(&env));
    ClientMsg::Update.write_to(&mut client).unwrap();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || daemon_log(&env).contains("carried over")), "no handover: {}", daemon_log(&env));
    let log = daemon_log(&env);
    assert!(log.contains("handover: 1 panes"), "the starting pane was not waited for: {log}");
    assert!(!log.contains("update failed") && !log.contains("failed to launch"), "{log}");
    type_line(&mut client, "echo AFTER-$((6*7))");
    assert!(wait_for(&mut client, "AFTER-42", Duration::from_secs(5)), "the pane came over without its shell: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// The server's own `open` helper, reached only from the default state root, so HOME is short enough for a socket path.
#[test]
fn the_open_helper_still_starts_under_a_slow_broker() {
    use std::os::unix::process::CommandExt as _;
    let home = PathBuf::from(format!("/tmp/nerd-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let nerd = home.join("Library/Application Support/nerd");
    std::fs::create_dir_all(&nerd).unwrap();
    std::fs::write(nerd.join("config.json"), r#"{"tmux": "new_window"}"#).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nerd"));
    unsafe {
        cmd.pre_exec(|| nix::unistd::setsid().map(|_| ()).map_err(std::io::Error::from));
    }
    let _daemon = DaemonGuard(
        cmd.arg("--daemon")
            .env("HOME", &home)
            .env("SHELL", "/bin/sh")
            .env("NERD_BROKER_DELAY_MS", "1000")
            .env_remove("NERD_STATE_DIR")
            .env_remove("NERD_SOCKET")
            .env_remove("NERD_INSTANCE")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let env = Env { dir: home.clone(), socket: nerd.join("nerd.sock") };
    let log = || std::fs::read_to_string(nerd.join("daemon.log")).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut s = loop {
        match UnixStream::connect(&env.socket) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < deadline, "no socket: {e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let hello = serde_json::json!({"Hello": {"cwd": home, "cols": 80, "rows": 24, "mux": true, "terminal": "/nonexistent/Nope.app"}});
    s.write_all(format!("{hello}\n").as_bytes()).unwrap();
    // `open` fails at once; what it printed reaches the log only through its attached master.
    assert!(wait_reading(&mut s, Duration::from_secs(10), || log().contains("open said")), "{}", log());
    assert!(log().contains("Nope.app cannot be opened"), "the helper's output was not read: {}", log());
    assert!(!log().contains("open outside tmux failed"), "{}", log());
    let _ = std::fs::remove_dir_all(&home);
}

/// Pane ids in the saved session.
fn saved_ids(env: &Env) -> Vec<u64> {
    let Some(v) = std::fs::read_to_string(env.dir.join("session.json")).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) else { return Vec::new() };
    let tabs = v["spaces"].as_array().into_iter().flatten().flat_map(|s| s["tabs"].as_array().into_iter().flatten());
    tabs.flat_map(|t| t["panes"].as_array().into_iter().flatten()).filter_map(|p| p["id"].as_u64()).collect()
}

#[test]
fn a_broker_silent_past_the_wait_fails_the_pane_and_its_late_answer_is_dropped() {
    let env = setup_env("silent-broker");
    let _daemon = slow_broker(&env, 6000, &[]);
    let t = Instant::now();
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(2)), "no frame: {}", daemon_log(&env));
    let failed = "pane 1: failed to launch /bin/sh with 1 argument: the broker did not answer";
    assert!(wait_reading(&mut client, Duration::from_secs(8), || daemon_log(&env).contains(failed)), "{}", daemon_log(&env));
    assert!(t.elapsed() < Duration::from_secs(6), "failed only after the answer was due: {:?}", t.elapsed());
    // The late answer for pane 1 comes at 6 s; the fresh space's pane 2 is still waiting then.
    assert!(wait_reading(&mut client, Duration::from_secs(4), || t.elapsed() > Duration::from_secs(7) && saved_ids(&env) == [2]), "{:?}: {}", saved_ids(&env), daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_broker_that_is_gone_fails_the_pane_at_once() {
    let env = setup_env("gone-broker");
    let daemon = slow_broker(&env, 3000, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(2)), "no frame: {}", daemon_log(&env));
    let found = Command::new("pgrep").args(["-P", &daemon.0.id().to_string(), "-f", "[-]-broker$"]).output().unwrap();
    let broker = String::from_utf8_lossy(&found.stdout).trim().to_string();
    assert!(Command::new("kill").args(["-9", &broker]).status().unwrap().success(), "no broker: {broker:?}");
    let t = Instant::now();
    let failed = "pane 1: failed to launch /bin/sh with 1 argument: nerd can start no more programs; choose Stop this server… in the menu, then start nerd again";
    assert!(wait_reading(&mut client, Duration::from_secs(4), || daemon_log(&env).contains(failed)), "{}", daemon_log(&env));
    assert!(t.elapsed() < Duration::from_secs(2), "failed only after the wait: {:?}", t.elapsed());
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Force Quit of the terminal app the server came from sends SIGTERM to the broker (seen on macOS 27, 2026-12-24).
#[test]
fn a_broker_told_to_terminate_still_opens_panes() {
    let env = setup_env("term-broker");
    let daemon = slow_broker(&env, 1500, &[]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(2)), "no frame: {}", daemon_log(&env));
    let children = |of: &str, what: &str| {
        let found = Command::new("pgrep").args(["-P", of, "-f", what]).output().unwrap();
        String::from_utf8_lossy(&found.stdout).trim().to_string()
    };
    let broker = children(&daemon.0.id().to_string(), "[-]-broker$");
    assert!(Command::new("kill").args(["-TERM", &broker]).status().unwrap().success(), "no broker: {broker:?}");
    assert!(wait_reading(&mut client, Duration::from_secs(5), || !children(&broker, "/sh").is_empty()), "no pane: {}", daemon_log(&env));
    assert!(!daemon_log(&env).contains(&format!("broker pid {broker} ended")), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A server whose pane runs a stand-in for Claude Code and its hook: it notes how it was started, says its session, and
/// ends on SIGTERM.
struct Agent {
    env: Env,
    daemon: DaemonGuard,
    client: UnixStream,
    id: String,
    broker: String,
}

impl Agent {
    /// `shell_ends`: its shell ends on SIGTERM too, as fish does, after so many seconds; zsh and bash ignore it at their prompt.
    fn new(name: &str, shell_ends: Option<f32>) -> Agent {
        let env = setup_env(name);
        std::fs::write(env.dir.join(".zshrc"), format!("PATH={}:$PATH\n{}", env.dir.display(), shell_ends.map(|s| format!("trap 'sleep {s}; exit 0' TERM\n")).unwrap_or_default())).unwrap();
        let id = format!("{:08x}-1d2f-4e6a-9b8c-{:012x}", std::process::id(), name.bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(b))) & 0xffff_ffff_ffff);
        std::fs::write(env.dir.join("hook-confirmed.json"), r#"{"claude": "claude --resume=<id>"}"#).unwrap();
        let (bin, runs) = (env.dir.join("claude"), env.dir.join("runs"));
        std::fs::write(&bin, format!("#!/bin/sh\ntrap 'exit 143' TERM\nmkdir -p \"$NERD_STATE\"\necho {id} > \"$NERD_STATE/$NERD_PANE.session\"\necho idle > \"$NERD_STATE/$NERD_PANE\"\necho \"$$ $*\" >> {runs:?}\nwhile :; do sleep 0.1; done\n")).unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let daemon = slow_broker(&env, 1, &[("SHELL", "/bin/zsh".into()), ("ZDOTDIR", env.dir.clone().into())]);
        let mut client = connect(&env, 80, 24);
        assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
        let found = Command::new("pgrep").args(["-P", &daemon.0.id().to_string(), "-f", "[-]-broker$"]).output().unwrap();
        let broker = String::from_utf8_lossy(&found.stdout).trim().to_string();
        type_line(&mut client, "claude");
        let mut a = Agent { env, daemon, client, id, broker };
        a.runs(1);
        a
    }

    fn shell(&self) -> String {
        let found = Command::new("pgrep").args(["-P", &self.broker, "-f", "zsh"]).output().unwrap();
        String::from_utf8_lossy(&found.stdout).trim().to_string()
    }

    /// The pid and the arguments of each start.
    fn started(&self) -> Vec<String> {
        std::fs::read_to_string(self.env.dir.join("runs")).unwrap_or_default().lines().map(str::to_string).collect()
    }

    /// Whether the saved session names the agent's.
    fn known(&self) -> bool {
        std::fs::read_to_string(self.env.dir.join("session.json")).unwrap_or_default().contains(&self.id)
    }

    fn until(&mut self, what: &str, limit: Duration, done: impl Fn(&Agent) -> bool) {
        let mut client = self.client.try_clone().unwrap();
        assert!(wait_reading(&mut client, limit, || done(self)), "{what}: {:?} {}", self.started(), daemon_log(&self.env));
    }

    /// Started for the nth time, and its session known.
    fn runs(&mut self, n: usize) {
        self.until("not started", Duration::from_secs(45), |a| a.started().len() == n && a.known());
    }

    fn wait(&mut self, ms: u64) {
        wait_reading(&mut self.client, Duration::from_millis(ms), || false);
    }

    /// SIGTERM to the agent as last started, after `first`.
    fn terminate(&self, first: &[&str]) {
        let last = self.started().last().unwrap().split(' ').next().unwrap().to_string();
        assert!(Command::new("kill").arg("-TERM").args(first).arg(&last).status().unwrap().success(), "{first:?} {last}");
    }
}

/// The signal of a forced quit of the terminal app ends the agent too: it is resumed in its pane, and only then.
#[test]
fn an_agent_ended_with_a_forced_quit_is_resumed_and_one_that_ended_alone_is_not() {
    let mut a = Agent::new("cut-agent", None);
    a.terminate(&[]);
    a.until("still held", Duration::from_secs(10), |a| !a.known());
    a.wait(4000);
    assert_eq!(a.started().len(), 1, "resumed though only it was ended");

    type_line(&mut a.client, "claude");
    a.runs(2);
    // Keys of the last 2 s could be at the shell's prompt: such a pane is left alone.
    a.wait(2500);
    a.terminate(&[&a.broker]);
    a.runs(3);
    assert!(a.started()[2].ends_with(&format!(" --resume={}", a.id)), "{:?}", a.started());
    assert!(daemon_log(&a.env).contains("a broker had SIGTERM from pid"), "{}", daemon_log(&a.env));
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

/// The broker and the agents have the signal first, the server a moment later.
#[test]
fn a_logout_keeps_the_session_of_an_agent_that_ended_before_the_server() {
    logout("cut-logout", None);
}

#[test]
fn a_logout_keeps_the_pane_of_a_shell_that_ended_before_the_server() {
    logout("cut-logout-shell", Some(0.5));
}

#[test]
fn a_shell_ended_with_a_forced_quit_comes_back_and_its_agent_is_resumed() {
    let mut a = Agent::new("cut-shell", Some(0.5));
    a.wait(2500);
    a.terminate(&[&a.broker, &a.shell()]);
    a.runs(2);
    assert!(a.started()[1].ends_with(&format!(" --resume={}", a.id)), "{:?}", a.started());
    assert!(daemon_log(&a.env).contains("its process ended of the signal"), "{}", daemon_log(&a.env));
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

fn logout(name: &str, shell_ends: Option<f32>) {
    let mut a = Agent::new(name, shell_ends);
    // Nothing may resume it before the server stops.
    std::fs::remove_file(a.env.dir.join("hook-confirmed.json")).unwrap();
    a.wait(2500);
    a.terminate(&[&a.broker, &a.shell()]);
    a.wait(1500);
    assert!(Command::new("kill").args(["-TERM", &a.daemon.0.id().to_string()]).status().unwrap().success());
    a.until("not stopped", Duration::from_secs(5), |a| daemon_log(&a.env).contains("stopped by SIGTERM"));
    assert!(a.known(), "the session was lost: {}", daemon_log(&a.env));
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

/// The shell takes 2 s to end, so its exit falls into the update or after it.
#[test]
fn a_shell_ending_of_a_forced_quit_during_an_update_comes_back_and_its_agent_is_resumed() {
    let mut a = Agent::new("cut-shell-update", Some(2.0));
    a.wait(2500);
    a.terminate(&[&a.broker, &a.shell()]);
    a.until("no word", Duration::from_secs(5), |a| daemon_log(&a.env).contains("a broker had SIGTERM"));
    update_and_wait(&a.env, &mut a.client);
    a.runs(2);
    assert!(a.started()[1].ends_with(&format!(" --resume={}", a.id)), "{:?}", a.started());
    let log = daemon_log(&a.env);
    assert!(log.find("handover:") < log.find("its process ended of the signal"), "the exit came before the update: {log}");
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

/// As a broker of an older build ends: nothing tells the new build what runs in the panes, twice, and then a full restart.
#[test]
fn updates_with_the_broker_gone_and_a_restart_still_resume_the_agent() {
    let mut a = Agent::new("cut-gone", None);
    assert!(Command::new("kill").args(["-KILL", &a.broker]).status().unwrap().success());
    a.until("broker still there", Duration::from_secs(5), |a| daemon_log(&a.env).contains(&format!("broker pid {} ended: new panes cannot launch", a.broker)));
    for n in 1..=2 {
        ClientMsg::Update.write_to(&mut a.client).unwrap();
        a.until("no handover", Duration::from_secs(5), |a| daemon_log(&a.env).matches("carried over").count() == n);
        a.wait(2500);
        assert!(a.known(), "update {n} lost the session: {}", daemon_log(&a.env));
    }
    // A new conversation (`/clear`) is the one to come back, though nothing can tell what runs in the pane.
    let file = std::fs::read_dir(a.env.dir.join("agents")).unwrap().map(|e| e.unwrap().path()).find(|p| p.extension().is_some_and(|e| e == "session")).unwrap();
    let other = "0b5e7c3a-1d2f-4e6a-9b8c-3f4a5b6c7d8e";
    std::fs::write(&file, other).unwrap();
    a.until("the new session is not saved", Duration::from_secs(5), |a| std::fs::read_to_string(a.env.dir.join("session.json")).unwrap_or_default().contains(other));
    std::fs::write(&file, &a.id).unwrap();
    a.until("nor the next", Duration::from_secs(5), |a| a.known());
    assert!(Command::new("kill").args(["-TERM", &a.daemon.0.id().to_string()]).status().unwrap().success());
    a.until("not stopped", Duration::from_secs(5), |a| daemon_log(&a.env).contains("stopped by SIGTERM"));
    a.daemon = slow_broker(&a.env, 1, &[("SHELL", "/bin/zsh".into()), ("ZDOTDIR", a.env.dir.clone().into())]);
    a.client = connect(&a.env, 80, 24);
    a.runs(2);
    assert!(a.started()[1].ends_with(&format!(" --resume={}", a.id)), "{:?}", a.started());
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

impl Agent {
    /// The Mac froze or lost power: everything ends at once and nothing is saved last.
    fn crash(&mut self) {
        let mut all = vec![self.daemon.0.id().to_string(), self.broker.clone()];
        all.extend(self.shell().split_whitespace().map(str::to_string));
        let agent = self.started().last().unwrap().split(' ').next().unwrap().to_string();
        let _ = Command::new("kill").arg("-KILL").args(&all).arg(&agent).stderr(std::process::Stdio::null()).status();
        let _ = self.daemon.0.wait();
    }

    fn server(&self) -> DaemonGuard {
        slow_broker(&self.env, 1, &[("SHELL", "/bin/zsh".into()), ("ZDOTDIR", self.env.dir.clone().into())])
    }

    fn attach(&mut self) {
        self.client = connect(&self.env, 80, 24);
        let found = Command::new("pgrep").args(["-P", &self.daemon.0.id().to_string(), "-f", "[-]-broker$"]).output().unwrap();
        self.broker = String::from_utf8_lossy(&found.stdout).trim().to_string();
    }
}

/// The stale socket of a crash and several starts in the same moment, as two terminal windows at login make them.
#[test]
fn after_a_crash_many_starts_at_once_make_one_server_and_it_resumes_the_agent() {
    let mut a = Agent::new("cut-crash", None);
    a.crash();
    assert!(!daemon_log(&a.env).contains("stopped by"), "{}", daemon_log(&a.env));
    // The moment itself is too short to hit: with the lock taken, starts that find no server must wait, not serve.
    let lock = std::fs::File::options().create(true).truncate(false).write(true).open(a.env.dir.join("server.lock")).unwrap();
    let lock = nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusiveNonblock).map_err(|e| e.1).expect("a dead server still holds the lock");
    let mut servers: Vec<_> = std::thread::scope(|scope| {
        let starts: Vec<_> = (0..8).map(|_| scope.spawn(|| slow_broker(&a.env, 1, &[("SHELL", "/bin/zsh".into()), ("ZDOTDIR", a.env.dir.clone().into())]))).collect();
        std::thread::sleep(Duration::from_millis(1000));
        let started = daemon_log(&a.env).matches("server started").count();
        drop(lock);
        let servers = starts.into_iter().map(|s| s.join().unwrap()).collect();
        assert_eq!(started, 1, "served beside the lock's holder: {}", daemon_log(&a.env));
        servers
    });
    std::thread::sleep(Duration::from_secs(5));
    servers.retain_mut(|s| s.0.try_wait().unwrap().is_none());
    assert_eq!(servers.len(), 1, "{}", daemon_log(&a.env));
    a.daemon = servers.pop().unwrap();
    a.attach();
    a.runs(2);
    assert!(a.started()[1].ends_with(&format!(" --resume={}", a.id)), "{:?}", a.started());
    assert_eq!(daemon_log(&a.env).matches("resumed; typed:").count(), 1, "{}", daemon_log(&a.env));
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

/// A lock file that cannot be opened, as one a `sudo nerd` left, must not end the server and every pane with it at an Update.
#[test]
fn an_update_without_its_lock_file_keeps_the_panes() {
    let mut a = Agent::new("cut-lock", None);
    std::fs::remove_file(a.env.dir.join("server.lock")).unwrap();
    std::fs::create_dir(a.env.dir.join("server.lock")).unwrap();
    update_and_wait(&a.env, &mut a.client);
    a.wait(1500);
    assert!(daemon_log(&a.env).contains("going on without server.lock"), "{}", daemon_log(&a.env));
    assert!(a.daemon.0.try_wait().unwrap().is_none() && a.started().len() == 1 && a.known(), "{}", daemon_log(&a.env));
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

/// The Mac restarts again before the agent is up: the session is still known the time after, across an Update too.
#[test]
fn a_restart_before_the_agent_is_up_again_does_not_lose_its_session() {
    let mut a = Agent::new("cut-twice", None);
    let (bin, away) = (a.env.dir.join("claude"), a.env.dir.join("claude-away"));
    a.crash();
    std::fs::rename(&bin, &away).unwrap();
    std::fs::write(&bin, "#!/bin/sh\nsleep 1.5\nexit 1\n").unwrap();
    std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    a.daemon = a.server();
    a.attach();
    // Its agent is seen for a moment and fails, which is not the person closing it.
    a.wait(4500);
    assert!(a.known(), "lost at the first look: {}", daemon_log(&a.env));
    update_and_wait(&a.env, &mut a.client);
    a.wait(3000);
    assert!(a.known(), "lost at the update: {}", daemon_log(&a.env));
    a.crash();
    std::fs::rename(&away, &bin).unwrap();
    a.daemon = a.server();
    a.attach();
    a.runs(2);
    assert!(a.started()[1].ends_with(&format!(" --resume={}", a.id)), "{:?}", a.started());
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

/// The person was typing at the prompt the agent left: neither build adds its line to theirs.
#[test]
fn an_update_after_a_forced_quit_types_nothing_where_the_person_typed() {
    let mut a = Agent::new("cut-typed", None);
    a.wait(2500);
    a.terminate(&[&a.broker]);
    for c in "echo half".chars() {
        send_key(&mut a.client, c);
    }
    a.until("not given up", Duration::from_secs(5), |a| daemon_log(&a.env).contains("the pane was typed into"));
    update_and_wait(&a.env, &mut a.client);
    a.wait(4000);
    // Not the count of starts: the line would join theirs and start nothing.
    assert!(!daemon_log(&a.env).contains("resumed after the signal; typed:"), "typed into the person's line: {}", daemon_log(&a.env));
    assert!(a.known(), "the session was lost: {}", daemon_log(&a.env));
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

#[test]
fn an_update_right_after_a_forced_quit_still_resumes_the_agent() {
    let mut a = Agent::new("cut-update", None);
    a.wait(2500);
    a.terminate(&[&a.broker]);
    a.until("no word", Duration::from_secs(5), |a| daemon_log(&a.env).contains("a broker had SIGTERM"));
    update_and_wait(&a.env, &mut a.client);
    a.until("not resumed", Duration::from_secs(15), |a| a.started().len() == 2);
    assert!(a.started()[1].ends_with(&format!(" --resume={}", a.id)), "{:?}", a.started());
    let _ = std::fs::remove_dir_all(&a.env.dir);
}

/// As before panes started in the background: every failed pane is said, one fresh space is tried, and the client stays.
#[test]
fn a_restore_whose_panes_all_fail_keeps_the_client_and_tries_one_fresh_space() {
    let env = setup_env("restore-fails");
    let tab = |id: u64| serde_json::json!({"name": null, "layout": {"Pane": id}, "panes": [{"id": id, "cwd": env.dir, "argv": ["/bin/sh"], "agent_session": null, "title": null, "cols": 80, "rows": 24}], "focused": id});
    let snap = serde_json::json!({"version": 2, "active_space": 0, "spaces": [{"name": null, "cwd": env.dir, "tabs": [tab(1), tab(2)], "active_tab": 0}]});
    std::fs::write(env.dir.join("session.json"), snap.to_string()).unwrap();
    let _daemon = slow_broker(&env, 300, &[("SHELL", "/nonexistent/sh".into())]);
    let mut client = connect(&env, 80, 24);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(2)), "no frame: {}", daemon_log(&env));
    let failed = |n| daemon_log(&env).matches("failed to launch /nonexistent/sh").count() == n;
    assert!(wait_reading(&mut client, Duration::from_secs(5), || failed(3)), "two restored panes and one fresh space: {}", daemon_log(&env));
    let t = Instant::now();
    let mut buf = [0u8; 4096];
    while t.elapsed() < Duration::from_secs(2) {
        if let Ok(0) = client.read(&mut buf) {
            panic!("the client was detached: {}", daemon_log(&env));
        }
    }
    assert!(failed(3), "nothing more was tried: {}", daemon_log(&env));
    assert!(daemon_log(&env).contains("pane 3: failed to launch"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// Reads the client into `term` until its top row satisfies `want`; returns whether it did, and the row.
fn top_until(stream: &mut UnixStream, term: &mut vt100::Parser, timeout: Duration, want: impl Fn(&str) -> bool) -> (bool, String) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 65536];
    loop {
        let cols = term.screen().size().1;
        let row = term.screen().rows(0, cols).next().unwrap_or_default();
        if want(&row) {
            return (true, row);
        }
        if Instant::now() >= deadline {
            return (false, row);
        }
        match stream.read(&mut buf) {
            Ok(0) => return (false, row),
            Ok(n) => term.process(&buf[..n]),
            Err(_) => {}
        }
    }
}

/// Reads the client into `term` until its whole screen satisfies `want`; returns whether it did, and the screen.
fn screen_until(stream: &mut UnixStream, term: &mut vt100::Parser, timeout: Duration, want: impl Fn(&str) -> bool) -> (bool, String) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 65536];
    loop {
        let screen = term.screen().contents();
        if want(&screen) {
            return (true, screen);
        }
        if Instant::now() >= deadline {
            return (false, screen);
        }
        match stream.read(&mut buf) {
            Ok(0) => return (false, screen),
            Ok(n) => term.process(&buf[..n]),
            Err(_) => {}
        }
    }
}

fn click(w: &mut impl Write, column: u16, row: u16) {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
        ClientMsg::Event(Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE })).write_to(w).unwrap();
    }
}

/// A plugin with slots; `lines` go into its data folder as `file`, which the fixture sends after Connect.
fn slot_plugin(env: &Env, name: &str, extra: serde_json::Value, file: &str, lines: &[String]) -> PathBuf {
    let mut m = test_plugin(name, &["command"], &["command"], "hit");
    for (k, v) in extra.as_object().unwrap() {
        m[k] = v.clone();
    }
    let data = install_plugin(env, name, m);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join(file), lines.join("\n") + "\n").unwrap();
    data
}

fn wait_log(env: &Env, what: &str, n: usize) -> bool {
    let t = Instant::now();
    while daemon_log(env).matches(what).count() < n && t.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    daemon_log(env).matches(what).count() >= n
}

#[test]
fn a_slot_plugin_starts_with_the_server_its_segment_runs_its_command_and_it_is_back_after_an_update() {
    let env = setup_env("pl-slots");
    let seg = r#"{"Segment":{"id":"s","text":"hello-seg","role":"ok","command":"hit"}}"#.to_string();
    let data = slot_plugin(&env, "status", serde_json::json!({ "segments": [{ "id": "s" }] }), "send.jsonl", &[seg]);
    let _daemon = spawn_daemon(&env);
    assert!(wait_log(&env, "plugin status: connected", 1), "not started with the server, before any client: {}", daemon_log(&env));
    let mut client = connect(&env, 160, 30);
    let mut term = vt100::Parser::new(30, 160, 0);
    let (ok, row) = top_until(&mut client, &mut term, Duration::from_secs(10), |r| r.contains("hello-seg"));
    assert!(ok, "{row:?}\n{}", daemon_log(&env));
    let col = row[..row.find("hello-seg").unwrap()].chars().count() as u16;
    click(&mut client, col + 2, 0);
    let heard = || read(&data.join("events.log")).matches("\"id\":\"hit\"").count();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || heard() == 1), "a click on the segment ran nothing: {}", daemon_log(&env));

    update_and_wait(&env, &mut client);
    assert!(wait_log(&env, "plugin status: connected", 2), "not started again after the update: {}", daemon_log(&env));
    // A key takes the update's toast off the segments; the bytes read while waiting are gone, so a resize redraws it all.
    type_line(&mut client, "true");
    let mut term = vt100::Parser::new(30, 160, 0);
    ClientMsg::Event(Event::Resize(160, 30)).write_to(&mut client).unwrap();
    let (ok, row) = top_until(&mut client, &mut term, Duration::from_secs(10), |r| r.contains("hello-seg"));
    assert!(ok, "the segment did not come back: {row:?}\n{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_flood_of_slot_messages_ends_in_its_last_state_and_undeclared_slots_are_refused() {
    let env = setup_env("pl-flood");
    let mut lines = Vec::new();
    for i in 0..3000 {
        lines.push(format!(r#"{{"Segment":{{"id":"n","text":"n{i}","role":"warn"}}}}"#));
        lines.push(format!(r#"{{"Badges":{{"target":"tab","items":[{{"pane":1,"text":"{}"}}]}}}}"#, i % 100));
        if i == 10 {
            lines.push(r#"{"Badges":{"target":"tree","items":[{"path":"/tmp/x","text":"1"}]}}"#.into());
            lines.push(r#"{"Segment":{"id":"undeclared","text":"nope"}}"#.into());
            lines.push(r#"{"Segment":{"id":"n","text":"way too long for any segment"}}"#.into());
        }
    }
    lines.push(r#"{"Segment":{"id":"n","text":"final-state","role":"ok"}}"#.into());
    lines.push(r#"{"Badges":{"target":"tab","items":[{"pane":1,"text":"tb"}]}}"#.into());
    let data = slot_plugin(&env, "flood", serde_json::json!({ "segments": [{ "id": "n" }], "badges": ["tab"] }), "send.jsonl", &lines);
    let mut daemon = spawn_daemon(&env);
    let mut client = connect(&env, 160, 30);
    let mut term = vt100::Parser::new(30, 160, 0);
    let (ok, row) = top_until(&mut client, &mut term, Duration::from_secs(15), |r| r.contains("final-state") && r.contains("1 sh \u{b7} tb "));
    assert!(ok, "the last state did not stay: {row:?}\n{}", daemon_log(&env));
    let log = daemon_log(&env);
    let refused: Vec<&str> = log.lines().filter(|l| l.contains("plugin flood: Segment refused") || l.contains("plugin flood: Badges refused")).collect();
    assert_eq!(refused.len(), 2, "one WARN from the reader for the over-cap one, one from the ingest for the rest: {log}");
    assert!(refused.iter().all(|l| l.contains("WARN")), "{log}");
    assert!(refused.iter().any(|l| l.contains("Segment refused: segment \"way too long")), "{log}");
    assert!(refused.iter().any(|l| l.contains("Badges refused: badges on \"tree\" are not in its manifest")), "{log}");
    assert!(!row.contains("nope"));
    type_line(&mut client, "echo still-here");
    assert!(wait_for(&mut client, "still-here", Duration::from_secs(5)), "the server stopped answering");
    assert!(daemon.0.try_wait().unwrap().is_none());
    let _ = data;
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn what_a_plugin_showed_goes_when_it_dies() {
    let env = setup_env("pl-dies");
    let once = vec![r#"{"Segment":{"id":"s","text":"gone-soon"}}"#.to_string(), r#"{"Badges":{"target":"tab","items":[{"pane":1,"text":"zz"}]}}"#.to_string()];
    let data = slot_plugin(&env, "dies", serde_json::json!({ "segments": [{ "id": "s" }], "badges": ["tab"] }), "once.jsonl", &once);
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 160, 30);
    let mut term = vt100::Parser::new(30, 160, 0);
    let (ok, row) = top_until(&mut client, &mut term, Duration::from_secs(10), |r| r.contains("gone-soon") && r.contains("1 sh \u{b7} zz "));
    assert!(ok, "{row:?}\n{}", daemon_log(&env));
    let pid = plugin_pid(&data).unwrap();
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL).unwrap();
    let (ok, row) = top_until(&mut client, &mut term, Duration::from_secs(10), |r| !r.contains("gone-soon") && !r.contains("zz"));
    assert!(ok, "its segment and badge outlived it: {row:?}\n{}", daemon_log(&env));
    assert!(wait_log(&env, "plugin dies: connected", 2), "a slot plugin is started again: {}", daemon_log(&env));
    let (_, row) = top_until(&mut client, &mut term, Duration::from_secs(1), |_| false);
    assert!(!row.contains("gone-soon"), "nothing came back: it sent it only once: {row:?}");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_under_its_profile_answers_a_preview_of_its_file_type_and_is_asked_for_nothing_else() {
    let env = setup_env("pl-preview");
    let events = ["command", "preview_request"];
    let mut m = test_plugin("viewer", &events, &events, "hit");
    m["previews"] = serde_json::json!([{ "extensions": ["xyz"] }]);
    let data = install_plugin(&env, "viewer", m);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("preview.json"), r#"[[{"text":"from the sandboxed plugin","role":"ok"}]]"#).unwrap();
    let files = env.dir.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("a.xyz"), "plain xyz\n").unwrap();
    std::fs::write(files.join("b.txt"), "plain txt\n").unwrap();
    let _daemon = spawn_daemon(&env);
    assert!(wait_log(&env, "plugin viewer: connected", 1), "a preview plugin starts with the server: {}", daemon_log(&env));
    let mut client = connect_in(&env, &files, 160, 30);
    key(&mut client, KeyCode::Char('t'), KeyModifiers::ALT);
    let asked = || read(&data.join("events.log")).lines().filter(|l| l.contains("preview_request")).map(String::from).collect::<Vec<_>>();
    let mut term = vt100::Parser::new(30, 160, 0);
    // The tree opens on its first row; down until the .xyz file is the one selected.
    let t = Instant::now();
    while !asked().iter().any(|l| l.contains("a.xyz")) {
        assert!(t.elapsed() < Duration::from_secs(10), "never asked: {:?}\n{}", read(&data.join("events.log")), daemon_log(&env));
        key(&mut client, KeyCode::Down, KeyModifiers::NONE);
        screen_until(&mut client, &mut term, Duration::from_millis(300), |_| false);
    }
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("from the sandboxed plugin"));
    assert!(ok, "the answer was not drawn:\n{screen}\n{}", daemon_log(&env));
    assert!(screen.contains("a.xyz · 10B · viewer"), "{screen}");
    key(&mut client, KeyCode::Down, KeyModifiers::NONE);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("plain txt"));
    assert!(ok, "{screen}");
    let asked = asked();
    assert_eq!(asked.len(), 1, "one request, for its own type only: {asked:?}");
    assert!(asked[0].starts_with(r#"{"event":"preview_request","req":"#) && asked[0].contains(r#""cols":"#), "{}", asked[0]);
    assert!(!daemon_log(&env).contains("Preview refused"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn a_plugin_under_its_profile_fills_its_panel_when_it_opens_and_hears_the_row_clicked() {
    let env = setup_env("pl-panel");
    let events = ["command", "panel_opened", "panel_item"];
    let mut m = test_plugin("lister", &events, &events, "hit");
    m["panels"] = serde_json::json!([{ "id": "jobs", "title": "Jobs", "where": "global" }]);
    let data = install_plugin(&env, "lister", m);
    std::fs::create_dir_all(&data).unwrap();
    let panel = r#"{"Panel":{"id":"jobs","kind":"list","title":"Jobs now","items":[{"id":"job-1","label":"first-job","opens":true},{"id":"job-2","label":"second-job","detail":"2 min","role":"ok"}]}}"#;
    std::fs::write(data.join("panel.jsonl"), format!("{panel}\n")).unwrap();
    let _daemon = spawn_daemon(&env);
    assert!(wait_log(&env, "plugin lister: connected", 1), "a panel plugin starts with the server: {}", daemon_log(&env));
    let mut client = connect(&env, 160, 30);
    let mut term = vt100::Parser::new(30, 160, 0);
    // Its panel is the plugin group's last item, after its command.
    run_last_menu_item(&mut client);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("second-job") && s.contains("Jobs now"));
    assert!(ok, "the panel was not filled:\n{screen}\n{}", daemon_log(&env));
    let heard = || read(&data.join("events.log"));
    assert!(heard().contains(r#"{"event":"panel_opened","id":"jobs"}"#), "{}", heard());
    // A row that opens is heard and the panel stays for the plugin's next content.
    let (y, line) = screen.lines().enumerate().find(|(_, l)| l.contains("first-job")).unwrap();
    click(&mut client, line[..line.find("first-job").unwrap()].chars().count() as u16 + 2, y as u16);
    assert!(wait_reading(&mut client, Duration::from_secs(10), || heard().contains(r#"{"event":"panel_item","panel":"jobs","item":"job-1"}"#)), "{}", heard());
    let mut term = vt100::Parser::new(30, 160, 0);
    ClientMsg::Event(Event::Resize(160, 30)).write_to(&mut client).unwrap();
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("second-job") && s.contains("Jobs now"));
    assert!(ok, "a row that opens keeps the panel:\n{screen}");
    let (y, line) = screen.lines().enumerate().find(|(_, l)| l.contains("second-job")).unwrap();
    click(&mut client, line[..line.find("second-job").unwrap()].chars().count() as u16 + 2, y as u16);
    assert!(
        wait_reading(&mut client, Duration::from_secs(10), || heard().contains(r#"{"event":"panel_item","panel":"jobs","item":"job-2"}"#)),
        "the chosen row was not heard: {}\n{}",
        heard(),
        daemon_log(&env)
    );
    // The bytes read while waiting are gone, so a resize redraws it all.
    let mut term = vt100::Parser::new(30, 160, 0);
    ClientMsg::Event(Event::Resize(160, 30)).write_to(&mut client).unwrap();
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("spaces") && !s.contains("second-job"));
    assert!(ok, "chosen, the panel closes:\n{screen}");
    assert!(!daemon_log(&env).contains("Panel refused"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A templates/<folder> slot example, installed the way a user would: its folder renamed to the
/// manifest's own name. Returns that name and its plugin-data folder.
fn install_template(env: &Env, folder: &str) -> (String, PathBuf) {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates").join(folder);
    let text = std::fs::read_to_string(src.join("plugin.json")).unwrap();
    let name = serde_json::from_str::<serde_json::Value>(&text).unwrap()["name"].as_str().unwrap().to_string();
    let dst = env.dir.join("plugins").join(&name);
    std::fs::create_dir_all(&dst).unwrap();
    for f in ["plugin.json", "plugin.sh"] {
        std::fs::copy(src.join(f), dst.join(f)).unwrap();
    }
    let data = env.dir.join("plugin-data").join(&name);
    (name, data)
}

/// A folder outside nerd's state root, which a plugin's sandbox may read; `env.dir` itself is denied.
fn outside_dir(env: &Env, suffix: &str) -> PathBuf {
    let d = env.dir.with_file_name(format!("{}-{suffix}", env.dir.file_name().unwrap().to_string_lossy()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Opens the menu of the pane under the middle of the screen with a right click, and clicks the row holding `label`.
fn click_pane_menu_item(client: &mut UnixStream, term: &mut vt100::Parser, label: &str) {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let (rows, cols) = term.screen().size();
    // A right click that lands before the first frame is drawn is dropped, so it is sent again.
    let mut shown = (false, String::new());
    for _ in 0..4 {
        for kind in [MouseEventKind::Down(MouseButton::Right), MouseEventKind::Up(MouseButton::Right)] {
            ClientMsg::Event(Event::Mouse(MouseEvent { kind, column: cols * 2 / 3, row: rows / 2, modifiers: KeyModifiers::NONE })).write_to(&mut *client).unwrap();
        }
        shown = screen_until(client, term, Duration::from_secs(5), |s| s.contains(label));
        if shown.0 {
            break;
        }
    }
    let (ok, screen) = shown;
    assert!(ok, "pane menu item {label:?} not on screen:\n{screen}");
    let (y, line) = screen.lines().enumerate().find(|(_, l)| l.contains(label)).unwrap();
    click(client, line[..line.find(label).unwrap()].chars().count() as u16 + 2, y as u16);
}

#[test]
fn the_badges_template_marks_big_files_in_the_tree_and_the_tab() {
    let env = setup_env("tpl-badges");
    let (name, _data) = install_template(&env, "badges");
    let files = outside_dir(&env, "files");
    std::fs::write(files.join("large.bin"), vec![0u8; 2 * 1024 * 1024]).unwrap();
    std::fs::write(files.join("small.txt"), "tiny\n").unwrap();
    let _daemon = spawn_daemon(&env);
    assert!(wait_log(&env, &format!("plugin {name}: connected"), 1), "not started with the server: {}", daemon_log(&env));
    let mut client = connect_in(&env, &files, 160, 30);
    let mut term = vt100::Parser::new(30, 160, 0);
    let (ok, row) = top_until(&mut client, &mut term, Duration::from_secs(10), |r| r.contains("1 big"));
    assert!(ok, "no tab badge: {row:?}\n{}", daemon_log(&env));
    key(&mut client, KeyCode::Char('t'), KeyModifiers::ALT);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("large.bin") && s.contains("small.txt"));
    assert!(ok, "the tree did not draw:\n{screen}\n{}", daemon_log(&env));
    // The preview header on the same row also names the selected file; only the tree's own row lacks " . ".
    let big_row = screen.lines().find(|l| l.contains("large.bin") && !l.contains('\u{b7}')).unwrap();
    let small_row = screen.lines().find(|l| l.contains("small.txt") && !l.contains('\u{b7}')).unwrap();
    assert!(big_row.contains("big"), "the big file has no badge: {big_row:?}");
    assert!(!small_row.contains("big"), "the small file was marked too: {small_row:?}");
    assert!(!daemon_log(&env).contains("Badges refused"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
    let _ = std::fs::remove_dir_all(&files);
}

#[test]
fn the_segment_template_shows_the_clock_and_a_click_refreshes_it() {
    let env = setup_env("tpl-segment");
    let (name, data) = install_template(&env, "segment");
    let _daemon = spawn_daemon(&env);
    assert!(wait_log(&env, &format!("plugin {name}: connected"), 1), "not started with the server: {}", daemon_log(&env));
    let mut client = connect(&env, 160, 30);
    let mut term = vt100::Parser::new(30, 160, 0);
    let (ok, row) = top_until(&mut client, &mut term, Duration::from_secs(10), |r| r.contains(':'));
    assert!(ok, "no clock segment: {row:?}\n{}", daemon_log(&env));
    let col = row.chars().position(|c| c == ':').map(|i| i.saturating_sub(1)).unwrap_or(0) as u16;
    click(&mut client, col, 0);
    let heard = || read(&data.join("events.log")).matches("\"id\":\"refresh\"").count();
    assert!(wait_reading(&mut client, Duration::from_secs(10), || heard() == 1), "a click on the segment ran nothing: {}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn the_preview_template_shows_only_error_and_warn_lines_of_a_log_file() {
    let env = setup_env("tpl-preview");
    let (name, data) = install_template(&env, "preview");
    let files = outside_dir(&env, "files");
    std::fs::write(files.join("app.log"), "2024-01-01 INFO starting\n2024-01-01 ERROR boom\n2024-01-01 WARN low disk\n2024-01-01 INFO done\n").unwrap();
    let _daemon = spawn_daemon(&env);
    assert!(wait_log(&env, &format!("plugin {name}: connected"), 1), "a preview plugin starts with the server: {}", daemon_log(&env));
    let mut client = connect_in(&env, &files, 160, 30);
    key(&mut client, KeyCode::Char('t'), KeyModifiers::ALT);
    let asked = || read(&data.join("events.log")).lines().filter(|l| l.contains("preview_request")).map(String::from).collect::<Vec<_>>();
    let mut term = vt100::Parser::new(30, 160, 0);
    let t = Instant::now();
    while !asked().iter().any(|l| l.contains("app.log")) {
        assert!(t.elapsed() < Duration::from_secs(10), "never asked: {:?}\n{}", read(&data.join("events.log")), daemon_log(&env));
        key(&mut client, KeyCode::Down, KeyModifiers::NONE);
        screen_until(&mut client, &mut term, Duration::from_millis(300), |_| false);
    }
    // The plain preview has these lines too: the plugin's is the one whose header names it.
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains(&format!("· {name}")) && s.contains("ERROR boom") && s.contains("WARN low disk"));
    assert!(ok, "the filtered preview did not draw:\n{screen}\n{}", daemon_log(&env));
    assert!(!screen.contains("INFO starting"), "an INFO line leaked into the preview:\n{screen}");
    assert!(!daemon_log(&env).contains("Preview refused"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
    let _ = std::fs::remove_dir_all(&files);
}

#[test]
fn the_panels_template_lists_a_pane_s_files_opens_one_in_place_and_groups_by_type() {
    let env = setup_env("tpl-panels");
    let (name, data) = install_template(&env, "panels");
    let files = outside_dir(&env, "files");
    std::fs::write(files.join("a.txt"), "hello from a\n").unwrap();
    std::fs::write(files.join("b.log"), "hello from b\n").unwrap();
    let _daemon = spawn_daemon(&env);
    assert!(wait_log(&env, &format!("plugin {name}: connected"), 1), "a panel plugin starts with the server: {}", daemon_log(&env));
    let mut client = connect_in(&env, &files, 160, 30);
    let mut term = vt100::Parser::new(30, 160, 0);
    let heard = || read(&data.join("events.log"));
    assert!(wait_reading(&mut client, Duration::from_secs(5), || heard().contains("pane_opened")), "no pane_opened heard: {}", daemon_log(&env));

    click_pane_menu_item(&mut client, &mut term, "Files here");
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("a.txt") && s.contains("b.log"));
    assert!(ok, "the list panel was not filled:\n{screen}\n{}", daemon_log(&env));
    assert!(heard().contains(r#""event":"panel_opened","id":"files","pane":"#), "opened from a pane's menu, it names the pane: {}", heard());
    let row = |screen: &str, label: &str| {
        let (y, line) = screen.lines().enumerate().find(|(_, l)| l.contains(label)).unwrap_or_else(|| panic!("no {label}:\n{screen}"));
        (line[..line.find(label).unwrap()].chars().count() as u16 + 2, y as u16)
    };
    let (x, y) = row(&screen, "a.txt");
    click(&mut client, x, y);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("hello from a") && s.contains("Back to the files"));
    assert!(ok, "the file opens in the same panel:\n{screen}\n{}", heard());
    let (x, y) = row(&screen, "Back to the files");
    click(&mut client, x, y);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("a.txt") && s.contains("b.log") && !s.contains("hello from a"));
    assert!(ok, "and back to the list:\n{screen}");
    // Esc closes it: the next menu would otherwise land in its filter box.
    key(&mut client, KeyCode::Esc, KeyModifiers::NONE);

    click_pane_menu_item(&mut client, &mut term, "By type");
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains(".txt") && s.contains(".log"));
    assert!(ok, "the tree panel was not filled:\n{screen}\n{}", daemon_log(&env));
    let (x, y) = row(&screen, ".log");
    click(&mut client, x, y);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("b.log") && !s.contains("hello from b"));
    assert!(ok, "the branch opens:\n{screen}");
    let (x, y) = row(&screen, "b.log");
    click(&mut client, x, y);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains("hello from b") && s.contains("Back to the files"));
    assert!(ok, "a file in the tree opens in the same panel:\n{screen}\n{}", heard());
    let (x, y) = row(&screen, "Back to the files");
    click(&mut client, x, y);
    let (ok, screen) = screen_until(&mut client, &mut term, Duration::from_secs(10), |s| s.contains(".txt") && !s.contains("hello from b"));
    assert!(ok, "and back to the tree:\n{screen}");
    assert!(!daemon_log(&env).contains("Panel refused"), "{}", daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
    let _ = std::fs::remove_dir_all(&files);
}

#[test]
fn a_plugin_installed_while_panes_are_open_hears_them_as_they_are() {
    let env = setup_env("pl-late");
    let _daemon = spawn_daemon(&env);
    let mut client = connect(&env, 100, 30);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(&env));
    // Installed after the pane opened: a slot plugin, so it starts as soon as the lock tells the server.
    let mut manifest = test_plugin("late", &["command", "pane_opened"], &["pane_opened"], "late");
    manifest["badges"] = serde_json::json!(["tab"]);
    let data = install_plugin(&env, "late", manifest);
    std::fs::write(env.dir.join("plugins.lock"), r#"[{"name":"late","source":"https://example.com/late.git","commit":"0000000000000000000000000000000000000000"}]"#).unwrap();
    let log = data.join("events.log");
    assert!(wait_reading(&mut client, Duration::from_secs(15), || read(&log).contains("\"event\":\"pane_opened\",\"pane\":1")), "{:?}\n{}", read(&log), daemon_log(&env));
    let _ = std::fs::remove_dir_all(&env.dir);
}

/// A yes at `nerd --install-hook` does what its table showed: an agent folder that appears while it waits is left
/// alone, and an agent already hooked is not written again.
#[test]
fn a_yes_at_the_install_prompt_does_what_it_showed() {
    let home = std::env::temp_dir().join(format!("nerd-prompt-yes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let state = home.join("state");
    std::fs::create_dir_all(home.join(".gemini")).unwrap();
    let start = || {
        Command::new(env!("CARGO_BIN_EXE_nerd"))
            .arg("--install-hook")
            .env("HOME", &home)
            .env("NERD_STATE_DIR", &state)
            .env_remove("NERD_SOCKET")
            .env_remove("NERD_INSTANCE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut first = start();
    first.stdin.take().unwrap().write_all(b"y\n").unwrap();
    assert!(first.wait_with_output().unwrap().status.success());
    let gemini = home.join(".gemini/settings.json");
    let _ = std::fs::remove_file(home.join(".gemini/settings.json.bak-nerd"));
    let before = std::fs::read(&gemini).unwrap();

    std::fs::create_dir_all(home.join(".qwen")).unwrap();
    let mut child = start();
    let mut out = child.stdout.take().unwrap();
    let mut asked = Vec::new();
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(&asked).contains("Install? [y/N] ") {
        let n = out.read(&mut chunk).unwrap();
        assert!(n > 0, "the prompt never came: {}", String::from_utf8_lossy(&asked));
        asked.extend_from_slice(&chunk[..n]);
    }
    let asked = String::from_utf8_lossy(&asked).into_owned();
    assert!(asked.contains("Qwen Code") && !asked.contains("Codex") && !asked.contains("Gemini CLI"), "{asked}");
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let mut said = String::new();
    out.read_to_string(&mut said).unwrap();
    assert!(child.wait().unwrap().success(), "{said}");
    assert!(std::fs::read_to_string(home.join(".qwen/settings.json")).unwrap().contains("nerd-agent-state.sh' idle qwen"), "what it showed is hooked: {said}");
    let confirmed = std::fs::read_to_string(state.join("hook-confirmed.json")).unwrap();
    assert!(!home.join(".codex/hooks.json").exists() && !confirmed.contains("codex"), "a folder that appeared while it asked is neither hooked nor recorded: {said}\n{confirmed}");
    assert_eq!(std::fs::read(&gemini).unwrap(), before, "an agent hooked before and not shown is not written: {said}");
    assert!(!home.join(".gemini/settings.json.bak-nerd").exists(), "and gains no backup");
    let _ = std::fs::remove_dir_all(&home);
}

/// What `nerd --install-hook` prints after the answer, and `nerd --uninstall-hook`, carry no format character from a manifest's title.
#[test]
fn install_and_uninstall_hook_print_no_format_characters() {
    let home = std::env::temp_dir().join(format!("nerd-prompt-bidi-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let state = home.join("state");
    std::fs::create_dir_all(state.join("plugins/bidi")).unwrap();
    std::fs::create_dir_all(home.join(".bidi")).unwrap();
    let manifest = serde_json::json!({
        "name": "bidi",
        "title": "Bi\u{202E}di",
        "agent": { "names": ["bidi"], "config": { "path": "~/.bidi/hooks.json", "shape": "nested" }, "arg": "bidi", "events": [{ "on": "Start", "do": "idle" }], "session": { "field": "sid", "kind": "word" }, "resume": ["bidi", "{id}"] }
    });
    std::fs::write(state.join("plugins/bidi/plugin.json"), manifest.to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .arg("--install-hook")
        .env("HOME", &home)
        .env("NERD_STATE_DIR", &state)
        .env_remove("NERD_SOCKET")
        .env_remove("NERD_INSTANCE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let said = String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned();
    assert!(said.contains("Bidi: ") && !said.contains('\u{202E}'), "{said:?}");
    let out = Command::new(env!("CARGO_BIN_EXE_nerd"))
        .arg("--uninstall-hook")
        .env("HOME", &home)
        .env("NERD_STATE_DIR", &state)
        .env_remove("NERD_SOCKET")
        .env_remove("NERD_INSTANCE")
        .output()
        .unwrap();
    let gone = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(gone.contains("Removed from Bidi") && !gone.contains('\u{202E}'), "{gone:?}");
    let _ = std::fs::remove_dir_all(&home);
}

/// `nerd --install-hook` exits non-zero whenever something it was to do was not done, asked or not, and a
/// prompt that only confirms resume lines says so.
#[test]
fn the_install_prompt_fails_loudly_and_a_confirmation_says_confirm() {
    use std::os::unix::fs::PermissionsExt;
    let home = std::env::temp_dir().join(format!("nerd-prompt-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let state = home.join("state");
    std::fs::create_dir_all(state.join("plugins/aide")).unwrap();
    let manifest = serde_json::json!({
        "name": "aide",
        "title": "Aide",
        "agent": { "names": ["aide"], "config": { "path": "~/.aide/hooks.json", "shape": "nested" }, "arg": "aide", "events": [{ "on": "Stop", "do": "idle" }], "session": { "field": "sid", "kind": "word" }, "resume": ["aide", "--resume", "{id}"] }
    });
    std::fs::write(state.join("plugins/aide/plugin.json"), manifest.to_string()).unwrap();
    let run = |answer: &[u8]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nerd"))
            .arg("--install-hook")
            .env("HOME", &home)
            .env("NERD_STATE_DIR", &state)
            .env_remove("NERD_SOCKET")
            .env_remove("NERD_INSTANCE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(answer).unwrap();
        let out = child.wait_with_output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    std::fs::create_dir_all(home.join(".gemini")).unwrap();
    std::fs::write(home.join(".gemini/settings.json"), "{not json").unwrap();
    let (code, said) = run(b"y\n");
    assert!(said.contains("Install? [y/N]") && said.contains("Gemini CLI: not installed"), "{said}");
    assert_eq!(code, Some(1), "asked, and the install failed: {said}");

    std::fs::write(home.join(".gemini/settings.json"), "{}").unwrap();
    assert_eq!(run(b"y\n").0, Some(0));
    let gemini = home.join(".gemini/settings.json");
    // still nerd's, so nothing is asked; no longer JSON, so the install fails
    std::fs::write(&gemini, format!("{}\n}}", std::fs::read_to_string(&gemini).unwrap())).unwrap();
    let (code, said) = run(b"");
    assert!(!said.contains("[y/N]") && said.contains("Gemini CLI: not installed"), "{said}");
    assert_eq!(code, Some(1), "nothing asked, and the install failed: {said}");
    std::fs::write(&gemini, "{}").unwrap();
    assert_eq!(run(b"y\n").0, Some(0));

    let confirmed = state.join("hook-confirmed.json");
    std::fs::write(&confirmed, r#"{"gemini": "gemini --resume <old>"}"#).unwrap();
    let (code, said) = run(b"");
    assert!(!said.contains("[y/N]") && code == Some(0), "a built-in agent's new line is not asked about: {said}");
    std::fs::create_dir_all(home.join(".aide")).unwrap();
    assert_eq!(run(b"y\n").0, Some(0));
    std::fs::write(&confirmed, r#"{"aide": "aide --resume <old>"}"#).unwrap();
    let (code, said) = run(b"n\n");
    assert!(said.contains("Confirm? [y/N]") && !said.contains("Install?") && said.contains("Nothing confirmed"), "{said}");
    assert_eq!(code, Some(0));

    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (code, said) = run(b"y\n");
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(said.contains(&confirmed.display().to_string()) && !said.contains("resume line confirmed"), "{said}");
    assert_eq!(code, Some(1), "nothing was recorded: {said}");
    let _ = std::fs::remove_dir_all(&home);
}

/// Opens `a.txt` of a folder of its own in nerd's editor, through the file tree, and types `!` into it: an unsaved
/// edit the server holds in memory only. Returns the client and the file.
fn an_unsaved_edit_in_nerds_editor(env: &Env) -> (UnixStream, PathBuf) {
    let work = env.dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let file = work.join("a.txt");
    std::fs::write(&file, "one\n").unwrap();
    let mut client = connect_in(env, &work, 160, 40);
    assert!(wait_for(&mut client, "spaces", Duration::from_secs(5)), "no frame: {}", daemon_log(env));
    key(&mut client, KeyCode::Char('t'), KeyModifiers::ALT);
    assert!(wait_for(&mut client, "a.txt", Duration::from_secs(5)), "no tree: {}", daemon_log(env));
    key(&mut client, KeyCode::Down, KeyModifiers::NONE);
    send_enter(&mut client);
    let (ok, seen) = wait_text(&mut client, "a.txt · line 1, col 1", Duration::from_secs(5));
    let tail: String = seen.chars().rev().take(4000).collect::<Vec<_>>().into_iter().rev().collect();
    assert!(ok, "not open in nerd's editor: {tail}\n{}", daemon_log(env));
    send_key(&mut client, '!');
    let (ok, seen) = wait_text(&mut client, "unsaved", Duration::from_secs(5));
    let tail: String = seen.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
    assert!(ok, "no unsaved edit: {tail}\n{}", daemon_log(env));
    assert_eq!(std::fs::read(&file).unwrap(), b"one\n", "nothing written");
    (client, file)
}

fn unsaved_json(env: &Env) -> PathBuf {
    env.dir.join("unsaved.json")
}

/// Waits up to 5 s for `line` in the server's log.
fn log_says(env: &Env, line: &str) -> bool {
    let t = Instant::now();
    while !daemon_log(env).contains(line) && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    daemon_log(env).contains(line)
}

#[test]
fn an_unsaved_edit_goes_to_unsaved_json_on_sigterm_and_the_next_server_takes_it_back() {
    let env = setup_env("unsaved-term");
    let mut daemon = spawn_daemon(&env);
    let (_client, file) = an_unsaved_edit_in_nerds_editor(&env);
    assert!(Command::new("kill").args(["-TERM", &daemon.0.id().to_string()]).status().unwrap().success());
    assert!(wait_exit(&mut daemon.0, Duration::from_secs(10)).success());
    let kept = std::fs::read_to_string(unsaved_json(&env)).unwrap_or_default();
    assert!(kept.contains(&file.canonicalize().unwrap().display().to_string()) && kept.contains("!one"), "the stop kept the edit: {kept:?}\n{}", daemon_log(&env));

    let _next = spawn_daemon(&env);
    assert!(log_says(&env, "unsaved edits of 1 files came back from unsaved.json"), "{}", daemon_log(&env));
    assert!(!unsaved_json(&env).exists(), "taken in, the file goes");
    assert_eq!(std::fs::read(&file).unwrap(), b"one\n", "still nothing written");
    let _ = std::fs::remove_dir_all(&env.dir);
}

#[test]
fn an_unsaved_edit_crosses_an_update_and_a_failed_one_leaves_no_unsaved_json() {
    let env = setup_env("unsaved-update");
    let exe = env.dir.join("nerd");
    std::fs::copy(env!("CARGO_BIN_EXE_nerd"), &exe).unwrap();
    let _daemon = spawn_daemon_without(&env, &exe, "xterm-256color", true, &[]);
    let (mut client, _) = an_unsaved_edit_in_nerds_editor(&env);
    ClientMsg::Update.write_to(&mut client).unwrap();
    assert!(log_says(&env, "carried over"), "no handover: {}", daemon_log(&env));
    assert!(log_says(&env, "unsaved edits of 1 files came back from unsaved.json"), "the new build took the edit: {}", daemon_log(&env));
    assert!(!unsaved_json(&env).exists());

    // The exec finds nothing at the server's own path: the edit stays in this server, and no file brings it back later.
    std::fs::remove_file(&exe).unwrap();
    ClientMsg::Update.write_to(&mut client).unwrap();
    assert!(log_says(&env, "update failed"), "{}", daemon_log(&env));
    let log = daemon_log(&env);
    assert_eq!(log.matches("unsaved edits of 1 files kept in unsaved.json").count(), 2, "kept before each exec: {log}");
    assert!(log.contains("unsaved.json removed: the update did not happen"), "{log}");
    assert!(!unsaved_json(&env).exists());
    let _ = std::fs::remove_dir_all(&env.dir);
}
