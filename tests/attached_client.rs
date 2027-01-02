//! What the shipped client does with a real terminal around it.
//!
//! The nodes here are stand-ins that answer an attachment and say nothing more:
//! the client takes the terminal over the moment it is accepted, which is all
//! these need.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use p2pmux::session_store::{SessionDescriptor, SessionRole, SessionStore, generate_id};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

const ENTER_ALTERNATE_SCREEN: &str = "\x1b[?1049h";
const LEAVE_ALTERNATE_SCREEN: &str = "\x1b[?1049l";
const ACCEPTS: &str = "{\"type\":\"attach_accepted\",\"generation\":1}\n";
const BUSY: &str = "{\"type\":\"attach_rejected\",\"reason\":\"already attached\"}\n";

fn temporary_home(label: &str) -> PathBuf {
    // Short, because a Unix socket path has to fit in about a hundred bytes.
    let home = PathBuf::from(format!("/tmp/p2pmux-at-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).expect("home");
    home
}

/// Record a session whose socket answers every attachment with `answer`.
fn stand_in_session(home: &Path, name: &str, created_at: u64, answer: &'static str) {
    let socket = home.join(format!("{name}.sock"));
    let listener = UnixListener::bind(&socket).expect("socket");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|count| count > 0) {
                    let reply = if line.contains("\"probe\"") {
                        "{\"type\":\"probe_ack\"}\n"
                    } else if line.contains("\"hello\"") {
                        answer
                    } else {
                        ""
                    };
                    if stream.write_all(reply.as_bytes()).is_err() {
                        break;
                    }
                    line.clear();
                }
            });
        }
    });
    let mut descriptor = SessionDescriptor::new(
        generate_id().expect("id"),
        name.to_owned(),
        socket,
        std::process::id(),
        SessionRole::Coordinator,
    );
    descriptor.created_at = created_at;
    SessionStore::at(
        SessionStore::sessions_dir_for_home(home),
        home.to_path_buf(),
    )
    .write(&descriptor)
    .expect("descriptor");
}

/// The shipped binary running on a terminal of its own.
struct OnATerminal {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    closed: Arc<AtomicBool>,
    reader: thread::JoinHandle<()>,
    output: mpsc::Receiver<Vec<u8>>,
    seen: String,
}

impl OnATerminal {
    fn run(home: &Path, args: &[&str]) -> Self {
        Self::run_as("xterm-256color", home, args)
    }

    fn run_as(term: &str, home: &Path, args: &[&str]) -> Self {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("a pty");
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_p2pmux"));
        command.args(args);
        command.env("HOME", home);
        command.env("P2PMUX_TELEMETRY", "0");
        command.env("TERM", term);
        for name in [
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "P2PMUX_PANE_ID",
            "P2PMUX_SOCK",
        ] {
            command.env_remove(name);
        }
        let child = pty.slave.spawn_command(command).expect("spawn");
        drop(pty.slave);
        let (chunks, output) = mpsc::channel();
        let mut reader = pty.master.try_clone_reader().expect("reader");
        let closed = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&closed);
        let fd = pty.master.as_raw_fd().expect("master fd");
        let reader = thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            // Waits in slices, because a thread blocked in a read would hold the
            // terminal open after `close`.
            while !stop.load(Ordering::Acquire) {
                let mut ready = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid `pollfd`, and `close` keeps `fd` open until
                // this thread has ended.
                if unsafe { libc::poll(&mut ready, 1, 50) } == 0 {
                    continue;
                }
                let Ok(count) = reader.read(&mut buffer) else {
                    break;
                };
                if count == 0 || chunks.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            master: pty.master,
            closed,
            reader,
            output,
            seen: String::new(),
        }
    }

    fn wait_for(&mut self, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.seen.contains(wanted) {
            assert!(
                Instant::now() < deadline,
                "never wrote {wanted:?}: {:?}",
                self.seen
            );
            if let Ok(chunk) = self.output.recv_timeout(Duration::from_millis(100)) {
                self.seen.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
    }

    fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([
                &format!("-{signal}"),
                &self.child.process_id().expect("pid").to_string(),
            ])
            .status()
            .expect("kill");
        assert!(sent.success());
    }
}

/// Closing the window takes the terminal away as well as sending the hangup. The
/// keyboard thread then never returned, and waiting for it left p2pmux running
/// at a full core with nobody to see it.
#[test]
fn closing_the_terminal_ends_the_client() {
    let home = temporary_home("gone");
    stand_in_session(&home, "quiet", 1, ACCEPTS);
    let mut client = OnATerminal::run(&home, &["attach", "quiet"]);
    client.wait_for(ENTER_ALTERNATE_SCREEN);
    // The keyboard thread starts after that, and only hangs if it is already
    // waiting for a key when the terminal goes.
    thread::sleep(Duration::from_secs(1));
    let OnATerminal {
        mut child,
        master,
        closed,
        reader,
        ..
    } = client;
    closed.store(true, Ordering::Release);
    reader.join().expect("reader");
    drop(master);

    let deadline = Instant::now() + Duration::from_secs(20);
    while child.try_wait().expect("wait").is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("still running after its terminal closed");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_dir_all(&home);
}

fn a_signal_restores_the_terminal(signal: &str, number: u32) {
    let home = temporary_home(signal);
    stand_in_session(&home, "quiet", 1, ACCEPTS);
    let mut client = OnATerminal::run(&home, &["attach", "quiet"]);
    client.wait_for(ENTER_ALTERNATE_SCREEN);
    client.signal(signal);
    client.wait_for(LEAVE_ALTERNATE_SCREEN);
    assert_eq!(
        client.child.wait().expect("exit").exit_code(),
        128 + number,
        "a caller can still tell which signal ended it"
    );
    let _ = fs::remove_dir_all(&home);
}

/// Issue #177: bare `attach` stopped at the newest session even when that one
/// was open in another window, so an older free one could not be reached.
#[test]
fn bare_attach_passes_over_a_session_open_in_another_terminal() {
    let home = temporary_home("busy");
    stand_in_session(&home, "older", 1, ACCEPTS);
    stand_in_session(&home, "newer", 2, BUSY);
    let mut client = OnATerminal::run(&home, &["attach"]);
    client.wait_for("p2pmux (older)");
    client.wait_for(ENTER_ALTERNATE_SCREEN);
    client.signal("TERM");
    client.wait_for(LEAVE_ALTERNATE_SCREEN);
    let _ = client.child.wait();
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn bare_attach_names_the_sessions_when_every_one_is_open() {
    let home = temporary_home("full");
    stand_in_session(&home, "older", 1, BUSY);
    stand_in_session(&home, "newer", 2, BUSY);
    let mut client = OnATerminal::run(&home, &["attach"]);
    client.wait_for("already open in another terminal (newer, older)");
    client.wait_for("p2pmux create");
    assert!(!client.child.wait().expect("exit").success());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn sigterm_restores_the_terminal() {
    a_signal_restores_the_terminal("TERM", 15);
}

#[test]
fn sigint_restores_the_terminal() {
    a_signal_restores_the_terminal("INT", 2);
}

#[test]
fn sighup_restores_the_terminal() {
    a_signal_restores_the_terminal("HUP", 1);
}

/// Issue #176: a terminal that cannot move its cursor was sent a full screen of escapes.
#[test]
fn a_dumb_terminal_is_told_so_instead_of_drawn_on() {
    let home = temporary_home("dumb");
    for args in [&["create", "--name", "box"][..], &["attach"], &[]] {
        let mut client = OnATerminal::run_as("dumb", &home, args);
        client.wait_for("TERM=dumb");
        assert!(
            !client.seen.contains('\u{1b}'),
            "{args:?}: {:?}",
            client.seen
        );
    }
    fs::remove_dir_all(home).expect("remove home");
}
