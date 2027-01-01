//! A signal that stops the client has to give the terminal back first.
//!
//! The node here is a stand-in that accepts one attachment and says nothing
//! more: the client takes the terminal over the moment it is accepted, which is
//! all these need.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixListener,
    path::PathBuf,
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use p2pmux::session_store::{SessionDescriptor, SessionRole, SessionStore, generate_id};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

const ENTER_ALTERNATE_SCREEN: &str = "\x1b[?1049h";
const LEAVE_ALTERNATE_SCREEN: &str = "\x1b[?1049l";

/// A session whose socket accepts an attachment and then only listens.
fn quiet_session(signal: &str) -> PathBuf {
    // Short, because a Unix socket path has to fit in about a hundred bytes.
    let home = PathBuf::from(format!("/tmp/p2pmux-sig-{signal}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).expect("home");
    let socket = home.join("s.sock");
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
                        "{\"type\":\"attach_accepted\",\"generation\":1}\n"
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
    let store = SessionStore::at(SessionStore::sessions_dir_for_home(&home), home.clone());
    store
        .write(&SessionDescriptor::new(
            generate_id().expect("id"),
            String::from("quiet"),
            socket,
            std::process::id(),
            SessionRole::Coordinator,
        ))
        .expect("descriptor");
    home
}

fn a_signal_restores_the_terminal(signal: &str, number: u32) {
    let home = quiet_session(signal);
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("a pty");
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_p2pmux"));
    command.args(["attach", "quiet"]);
    command.env("HOME", &home);
    command.env("P2PMUX_TELEMETRY", "0");
    for name in [
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "P2PMUX_PANE_ID",
        "P2PMUX_SOCK",
    ] {
        command.env_remove(name);
    }
    let mut child = pty.slave.spawn_command(command).expect("spawn");
    drop(pty.slave);

    let (chunks, output) = mpsc::channel();
    let mut reader = pty.master.try_clone_reader().expect("reader");
    thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 || chunks.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut seen = String::new();
    let mut wait_for = |wanted: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !seen.contains(wanted) {
            assert!(
                Instant::now() < deadline,
                "never wrote {wanted:?}: {seen:?}"
            );
            if let Ok(chunk) = output.recv_timeout(Duration::from_millis(100)) {
                seen.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
    };

    wait_for(ENTER_ALTERNATE_SCREEN);
    let sent = Command::new("kill")
        .args([
            &format!("-{signal}"),
            &child.process_id().expect("pid").to_string(),
        ])
        .status()
        .expect("kill");
    assert!(sent.success());
    wait_for(LEAVE_ALTERNATE_SCREEN);
    assert_eq!(
        child.wait().expect("exit").exit_code(),
        128 + number,
        "a caller can still tell which signal ended it"
    );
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
