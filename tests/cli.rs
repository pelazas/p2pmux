use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::SocketAddr,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use iroh::{EndpointAddr, SecretKey};
use p2pmux::{
    session_store::{SessionDescriptor, SessionRole, SessionStore},
    ticket::JoinTicket,
};

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(args)
        // A developer running this from inside a pane has these set, and the
        // binary then refuses to open a session. The tests that want that
        // refusal set the variable themselves.
        .env_remove("P2PMUX_PANE_ID")
        .env_remove("P2PMUX_SOCK")
        .output()
        .expect("p2pmux binary should run")
}

/// Run against an isolated session store so tests never read the user's live sessions.
///
/// `XDG_STATE_HOME` outranks `HOME` where it is honoured, so a developer who has
/// one set would otherwise send the child straight back to their own sessions.
/// `XDG_CONFIG_HOME` outranks it the same way for `pairing.toml` and the display
/// name, which is how a machine that is genuinely in a fleet would leak into a
/// test asserting that this one is not.
fn run_with_home(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("P2PMUX_PANE_ID")
        .env_remove("P2PMUX_SOCK")
        .output()
        .expect("p2pmux binary should run")
}

/// `run_with_home`, in a session of its own, so the binary cannot reach the
/// terminal `cargo test` was typed in through `/dev/tty`.
fn run_without_a_terminal(home: &Path, args: &[&str]) -> std::process::Output {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(env!("CARGO_BIN_EXE_p2pmux"));
    command
        .args(args)
        .stdin(Stdio::null())
        .env("HOME", home)
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("P2PMUX_PANE_ID")
        .env_remove("P2PMUX_SOCK");
    // SAFETY: `setsid` is async-signal-safe and touches nothing of the parent's.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.output().expect("p2pmux binary should run")
}

#[test]
fn join_rejects_an_invalid_ticket_without_echoing_it() {
    let output = run(&["join", "not-a-ticket"]);

    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stdout.contains("TRUST WARNING"));
    assert!(stdout.contains("fully trusted shared-shell session"));
    // Neither a ticket nor a code by shape, so it is refused without a network round trip.
    assert!(stderr.contains("that is not a join code"));
    assert!(!stdout.contains("not-a-ticket"));
    assert!(!stderr.contains("not-a-ticket"));
}

#[test]
fn join_rejects_a_malformed_ticket_without_echoing_it() {
    let output = run(&["join", "p2pmux-v3:$$$notbase64$$$"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("invalid ticket format"));
    assert!(!stderr.contains("notbase64"));
}

#[test]
fn join_reports_an_unreachable_rendezvous_without_echoing_the_code() {
    // A code-shaped argument is exchanged for a ticket at the rendezvous, so this is the one
    // join path that can fail on the network. The code is a credential and the derived index
    // is one hash away from it, so neither may appear in what the user sees.
    let code = "4KP7Q-M2XRW";
    let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(["join", code])
        .env("P2PMUX_RENDEZVOUS_URL", "https://127.0.0.1:1")
        .env_remove("P2PMUX_PANE_ID")
        .env_remove("P2PMUX_SOCK")
        .output()
        .expect("p2pmux binary should run");

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains("rendezvous service is unreachable"),
        "unexpected stderr: {stderr}"
    );
    assert!(!stderr.contains(code));
    assert!(!stderr.contains("4KP7QM2XRW"));
}

#[test]
fn join_requires_a_ticket_argument() {
    let output = run(&["join"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("<TICKET>"));
}

#[test]
fn help_lists_the_local_terminal_command() {
    let output = run(&["--help"]);

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(stdout.contains("local"));
    assert!(stdout.contains("local interactive shell"));
    assert!(stdout.contains("reusable shared-session ticket"));
    assert!(stdout.contains("join code or a reusable shared-session ticket"));
    assert!(stdout.contains("ticket"));
    assert!(stdout.contains("full reusable join ticket"));
}

/// The listing is spelled `list`, and `ls` still reaches it.
///
/// Renaming the command a user types every day is only worth doing if the old
/// spelling keeps working: `ls` is in scripts, in shell history and in three
/// releases' worth of documentation, and a rename that breaks those buys a
/// nicer name at the price of every one of them.
#[test]
fn list_and_its_ls_alias_print_the_same_sessions() {
    let session = FakeSession::hosted("lisbon");

    let long = run_with_home(session.home(), &["list"]);
    let short = run_with_home(session.home(), &["ls"]);

    assert!(long.status.success());
    assert!(short.status.success());
    let listed = String::from_utf8(long.stdout).expect("stdout should be UTF-8");
    assert!(listed.contains("lisbon"), "{listed}");
    assert!(listed.contains("coordinator"), "{listed}");
    assert_eq!(
        listed,
        String::from_utf8(short.stdout).expect("stdout should be UTF-8")
    );
}

/// An empty listing says so, rather than printing a header over nothing.
///
/// On a machine with no sessions -- a box you have just installed p2pmux on,
/// which is exactly when somebody runs this to see what it does -- the output
/// was a column header and one blank line. That is indistinguishable from a
/// listing that went wrong, and it is the only answer this command gives that
/// a person cannot act on.
#[test]
fn an_empty_listing_says_what_starts_a_session() {
    let session = FakeSession::empty();

    let output = run_with_home(session.home(), &["list"]);

    assert!(output.status.success());
    let listed = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(listed.contains("No sessions running"), "{listed}");
    assert!(
        listed.contains("`p2pmux` starts one"),
        "and what to do about it: {listed}"
    );
    assert!(
        !listed.contains("NAME"),
        "a header over nothing is what this replaces: {listed}"
    );
}

/// `list` is the one the help text teaches, so the rename reaches the place a
/// user goes to find out what the commands are.
#[test]
fn help_names_the_listing_command_list() {
    let output = run(&["--help"]);

    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(stdout.contains("list"), "{stdout}");
    assert!(stdout.contains("List the live sessions"), "{stdout}");
}

#[test]
fn ticket_prints_a_pasteable_ticket_that_join_would_accept() {
    let session = FakeSession::hosted("lisbon");
    let ticket = session.ticket.clone().expect("hosted sessions carry one");

    for args in [vec!["ticket"], vec!["ticket", "lisbon"]] {
        let output = run_with_home(session.home(), &args);

        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
        let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
        // stdout carries the ticket alone, so `p2pmux ticket | pbcopy` is directly pasteable.
        assert_eq!(
            JoinTicket::from_str(stdout.trim()).expect("printed ticket should parse"),
            JoinTicket::from_str(&ticket).expect("fixture ticket should parse")
        );
        assert!(stderr.contains("TRUST WARNING"));
        assert!(!stdout.contains("TRUST WARNING"));
    }
}

#[test]
fn ticket_reports_an_unknown_session_without_echoing_it() {
    let empty = FakeSession::empty();
    let unknown = "atlantis";
    for (args, expected) in [
        (vec!["ticket"], "no session was created on this machine"),
        (vec!["ticket", unknown], "no live session by that name"),
    ] {
        let output = run_with_home(empty.home(), &args);

        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
        assert!(stderr.contains(expected), "expected {expected} in {stderr}");
        assert!(output.stdout.is_empty());
        assert!(!stderr.contains(unknown));
    }
}

#[test]
fn ticket_refuses_a_session_this_machine_only_joined() {
    // A member's node never minted a ticket, so there is nothing to hand out — and saying so
    // beats printing the coordinator's ticket, which this machine does not have either.
    let session = FakeSession::joined("oslo");

    let output = run_with_home(session.home(), &["ticket", "oslo"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("joined, not created here"));
    assert!(output.stdout.is_empty());
}

#[test]
fn ticket_asks_for_a_name_when_several_sessions_are_hosted() {
    let mut session = FakeSession::hosted("porto");
    session.add_hosted("vienna");

    let output = run_with_home(session.home(), &["ticket"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("several sessions are hosted"));
    assert!(output.stdout.is_empty());
}

/// Run `p2pmux notify` with a hook payload on stdin and the pane environment a
/// hosted PTY would have provided.
fn run_notify(env: &[(&str, &str)], args: &[&str], stdin: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("p2pmux binary should run");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(stdin.as_bytes())
        .expect("hook payload should write");
    child.wait_with_output().expect("notify should exit")
}

#[test]
fn notify_reports_a_blocked_agent_to_the_pane_socket() {
    let directory = temporary_cache_home();
    fs::create_dir_all(&directory).expect("temporary directory");
    let socket = directory.join("node.sock");
    let listener = UnixListener::bind(&socket).expect("socket should bind");

    let accepted = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("producer should connect");
        let mut line = String::new();
        BufReader::new(stream)
            .read_line(&mut line)
            .expect("producer should write one line");
        line
    });

    // A turn that ends by asking a question: Claude fires `Stop`, which would
    // otherwise show as a finished agent nobody needs to look at.
    let output = run_notify(
        &[
            ("P2PMUX_PANE_ID", "7"),
            ("P2PMUX_SOCK", socket.to_str().expect("utf-8 path")),
        ],
        &["notify", "claude", "--status", "done"],
        r#"{"hook_event_name":"Stop","last_assistant_message":"Done. Should I push?","cwd":"/repo"}"#,
    );
    assert!(output.status.success(), "a hook must never fail its agent");

    let line = accepted.join().expect("listener thread");
    let message: serde_json::Value = serde_json::from_str(&line).expect("valid JSON line");
    assert_eq!(message["type"], "agent_status");
    assert_eq!(message["pane_id"], 7);
    assert_eq!(message["kind"], "claude");
    assert_eq!(message["status"], "pending");
    assert_eq!(message["cwd"], "/repo");
    // One line of the assistant's message rides along to the node that owns the
    // pane — this socket. That is as far as it goes: the roster the node then
    // publishes to peers has no field for it. See
    // `agent_roster_entry_never_carries_the_agents_message`.
    assert_eq!(message["message"], "Done. Should I push?");

    fs::remove_dir_all(&directory).expect("temporary directory should remove");
}

#[test]
fn notify_is_a_silent_no_op_outside_a_pane() {
    // Registered globally in a user's Claude config, this runs everywhere. A
    // non-zero exit or any stderr would surface as a hook failure in sessions
    // that have nothing to do with p2pmux.
    let output = run_notify(
        &[],
        &["notify", "claude", "--status", "running"],
        r#"{"hook_event_name":"PreToolUse"}"#,
    );
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A pane id with no socket, and a socket nothing is listening on, are the
    // same silent no-op rather than a hang or an error.
    let directory = temporary_cache_home();
    fs::create_dir_all(&directory).expect("temporary directory");
    let output = run_notify(
        &[
            ("P2PMUX_PANE_ID", "3"),
            (
                "P2PMUX_SOCK",
                directory.join("absent.sock").to_str().expect("utf-8 path"),
            ),
        ],
        &["notify", "claude", "--status", "running"],
        r#"{"hook_event_name":"PreToolUse"}"#,
    );
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    fs::remove_dir_all(&directory).expect("temporary directory should remove");
}

/// Write a pairing record into a sandbox HOME, optionally with an open window.
fn write_pairing(home: &Path, window_open: bool) {
    let directory = home.join(".config").join("p2pmux");
    fs::create_dir_all(&directory).expect("config directory");
    let mut record = String::from("ticket = \"p2pmux-v3:abc\"\naccepts_work = false\n");
    if window_open {
        let until = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_secs()
            + 600;
        record.push_str(&format!("pending_until = {until}\n"));
    }
    fs::write(directory.join("pairing.toml"), record).expect("pairing record should write");
}

/// An invitation nobody has accepted *yet* is not the same state as no
/// invitation, and `machines` used to print one sentence for both.
///
/// The node writes an arriving machine down on its own two-second scan rather
/// than at the moment the code is typed, so asking straight after pairing —
/// which is exactly when somebody asks — read as a pairing that never happened.
/// That is #92.
#[test]
fn machines_says_an_open_invitation_is_still_open_rather_than_that_nobody_paired() {
    let session = FakeSession::hosted("lisbon");
    write_pairing(session.home(), true);

    let output = run_with_home(session.home(), &["machines"]);

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(stdout.contains("An invitation is open"), "{stdout}");
    assert!(stdout.contains("ask again"), "{stdout}");
    assert!(
        !stdout.contains("No other machines paired yet"),
        "an open invitation is not nobody having paired: {stdout}"
    );
}

/// And with no invitation out, the original line is still the right one.
#[test]
fn machines_still_says_nobody_is_paired_when_no_invitation_is_open() {
    let session = FakeSession::hosted("lisbon");
    write_pairing(session.home(), false);

    let output = run_with_home(session.home(), &["machines"]);

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(stdout.contains("No other machines paired yet"), "{stdout}");
    assert!(!stdout.contains("An invitation is open"), "{stdout}");
}

/// A fleet is something a pairing makes, and the error has to say so.
///
/// It used to offer "or start a session with `p2pmux`" as an alternative, which
/// is a route that does not exist: only `p2pmux pair` and the add-machine panel
/// write a fleet. Somebody provisioning a VM would start a session, ask for a
/// token again, get the same error, and have nothing left to try.
///
/// Both spellings, because the old one is baked into machine images: they have
/// to fail the same way as well as work the same way.
#[test]
fn a_token_without_a_fleet_names_pairing_and_offers_no_other_route() {
    for command in [vec!["pair", "--token"], vec!["enroll"]] {
        let session = FakeSession::hosted("lisbon");

        let output = run_with_home(session.home(), &command);

        assert!(!output.status.success(), "{command:?}");
        let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
        assert!(
            stderr.contains("not in a fleet yet"),
            "{command:?}: {stderr}"
        );
        assert!(stderr.contains("p2pmux pair"), "{command:?}: {stderr}");
        assert!(
            !stderr.contains("start a session"),
            "{command:?} offers a route that makes no fleet: {stderr}"
        );
    }
}

/// The old spelling still works, and is no longer advertised.
///
/// `p2pmux enroll` is written into cloud-init files months before anything runs
/// them, so it has to keep working — and a person reading `--help` has to find
/// one way to add a machine rather than two.
#[test]
fn enroll_is_kept_for_machine_images_and_kept_out_of_the_help() {
    let session = FakeSession::hosted("lisbon");

    let help = run_with_home(session.home(), &["--help"]);
    let help = String::from_utf8(help.stdout).expect("stdout should be UTF-8");

    assert!(!help.contains("enroll"), "{help}");
    assert!(help.contains("pair"), "{help}");
}

#[test]
fn ctl_help_lists_the_six_verbs() {
    let output = run(&["ctl", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    for verb in ["machines", "agents", "spawn", "send", "focus", "events"] {
        assert!(help.contains(verb), "ctl help missing {verb}: {help}");
    }
}

#[test]
fn send_help_explains_the_pane_and_the_keys() {
    let output = run(&["ctl", "send", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(help.contains("ctl agents"), "{help}");
    assert!(help.contains("Enter"), "{help}");
    assert!(help.contains("--literal"), "{help}");
}

#[test]
fn send_rejects_a_pane_id_that_is_not_a_number() {
    let session = FakeSession::empty();
    let output = run_with_home(session.home(), &["ctl", "send", "-1", "x"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(stderr.contains("no such pane"), "{stderr}");
    assert!(!stderr.contains("unexpected argument"), "{stderr}");
}

#[test]
fn spawn_help_lists_new() {
    let output = run(&["ctl", "spawn", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).expect("stdout should be UTF-8");
    assert!(help.contains("--new"), "{help}");
}

#[test]
fn ctl_without_a_session_does_not_start_one() {
    let session = FakeSession::empty();
    let output = run_with_home(session.home(), &["ctl", "machines"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        stderr.contains("no live session here; start p2pmux first"),
        "{stderr}"
    );
    assert!(stderr.contains("then ctl talks to it"), "{stderr}");
}

fn minted_ticket() -> JoinTicket {
    JoinTicket::mint(
        EndpointAddr::new(SecretKey::from_bytes(&[9; 32]).public())
            .with_ip_addr(SocketAddr::from(([127, 0, 0, 1], 4242))),
    )
    .expect("ticket should mint")
}

/// A session store the binary will read through `HOME`, holding descriptors whose sockets
/// answer a liveness probe.
///
/// The probe responders matter: `list_live` treats a socket that does not reply `probe_ack` as a
/// dead session and deletes the record, so a fixture without them reports nothing at all.
struct FakeSession {
    home: PathBuf,
    sockets: PathBuf,
    store: SessionStore,
    served: usize,
    ticket: Option<String>,
}

impl FakeSession {
    fn empty() -> Self {
        let home = temporary_cache_home();
        // A Unix socket path has to fit in `sun_path` (104 bytes on macOS), which the descriptive
        // per-test home blows through on its own. Sockets get their own short directory.
        let sockets = std::env::temp_dir().join(format!(
            "p2ps{}-{}",
            std::process::id(),
            TEMPORARY_CACHE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let store = SessionStore::at(SessionStore::sessions_dir_for_home(&home), sockets.clone());
        fs::create_dir_all(&sockets).expect("socket directory");
        Self {
            home,
            sockets,
            store,
            served: 0,
            ticket: None,
        }
    }

    fn hosted(name: &str) -> Self {
        let mut value = Self::empty();
        value.ticket = Some(value.write(name, SessionRole::Coordinator));
        value
    }

    fn joined(name: &str) -> Self {
        let mut value = Self::empty();
        value.write(name, SessionRole::Member);
        value
    }

    fn add_hosted(&mut self, name: &str) {
        self.write(name, SessionRole::Coordinator);
    }

    /// Writes one descriptor and returns the ticket it carries, if any.
    fn write(&mut self, name: &str, role: SessionRole) -> String {
        let id = p2pmux::session_store::generate_id().expect("session id");
        let socket = self.sockets.join(format!("{}.sock", self.served));
        self.served += 1;
        serve_probes(UnixListener::bind(&socket).expect("session socket should bind"));
        let ticket = minted_ticket().to_string();
        let mut descriptor = SessionDescriptor::new(
            id,
            name.to_owned(),
            socket,
            std::process::id(),
            role.clone(),
        );
        if role == SessionRole::Coordinator {
            descriptor.ticket = Some(ticket.clone());
        }
        self.store
            .write(&descriptor)
            .expect("descriptor should write");
        ticket
    }

    fn home(&self) -> &Path {
        &self.home
    }
}

/// Answer `list_live`'s probe on a background thread for as long as the test binary runs.
///
/// The thread is deliberately detached: removing the socket file in `Drop` is what retires it,
/// and a blocked `accept` on an unlinked path costs nothing until the process exits.
fn serve_probes(listener: UnixListener) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.write_all(b"{\"type\":\"probe_ack\"}\n");
            let _ = stream.flush();
        }
    });
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
        let _ = fs::remove_dir_all(&self.sockets);
    }
}

static TEMPORARY_CACHE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[test]
fn a_session_inside_a_pane_is_refused() {
    for args in [
        &[][..],
        &["local"],
        &["create"],
        &["join", "not-a-ticket"],
        &["attach"],
        &["--resume"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
            .args(args)
            .env("P2PMUX_PANE_ID", "1")
            .output()
            .expect("p2pmux binary should run");
        assert!(!output.status.success(), "{args:?} opened a nested session");
        let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
        assert!(
            stderr.contains("Unset P2PMUX_PANE_ID"),
            "{args:?} stderr: {stderr}"
        );
    }
}

#[test]
fn commands_meant_to_run_inside_a_pane_still_do() {
    let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(["list"])
        .env("P2PMUX_PANE_ID", "1")
        .output()
        .expect("p2pmux binary should run");
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    assert!(
        !stderr.contains("Unset P2PMUX_PANE_ID"),
        "list was treated as opening a session: {stderr}"
    );
}

#[test]
fn version_is_a_command_and_trailing_arguments_are_rejected() {
    let version = run(&["version"]);
    assert!(version.status.success());
    let text = String::from_utf8(version.stdout).expect("stdout should be UTF-8");
    assert!(text.starts_with("p2pmux "), "{text}");

    let flag = run(&["--version"]);
    assert!(flag.status.success());
    let flag_text = String::from_utf8(flag.stdout).expect("stdout should be UTF-8");
    assert_eq!(flag_text, text);

    let extra = run(&["--version", "extra"]);
    assert!(!extra.status.success());
}

#[test]
fn a_closed_stdout_exits_without_a_panic() {
    // Isolated home: `list` reads the session store, and the real one is not
    // this test's to sweep.
    let home = temporary_cache_home();
    fs::create_dir_all(&home).expect("temp home");
    for args in [
        &["--version"][..],
        &["version"],
        &["completions", "bash"],
        &["list"],
        &["man"],
    ] {
        let (read, write) = std::io::pipe().expect("pipe");
        drop(read);
        let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
            .args(args)
            .stdout(write)
            .stderr(Stdio::piped())
            .env("HOME", &home)
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("P2PMUX_PANE_ID")
            .env_remove("P2PMUX_SOCK")
            .output()
            .expect("p2pmux binary should run");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked") && output.status.code() != Some(101),
            "{args:?} status {:?} stderr {stderr}",
            output.status
        );
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn completions_and_the_man_page_print_without_a_runtime() {
    let completions = run(&["completions", "zsh"]);
    assert!(completions.status.success());
    let script = String::from_utf8(completions.stdout).expect("stdout should be UTF-8");
    assert!(script.contains("p2pmux"), "{script}");
    assert!(script.contains("COMPLETE=\"zsh\""), "{script}");

    let manual = run(&["man"]);
    assert!(manual.status.success());
    let page = String::from_utf8(manual.stdout).expect("stdout should be UTF-8");
    assert!(page.contains(".TH"), "{page}");
    assert!(
        page.contains(&format!("p2pmux {}", env!("CARGO_PKG_VERSION"))),
        "{page}"
    );
    assert!(!page.contains("Spike"), "{page}");
    assert!(!page.contains("p2pmux-attach(1)"), "{page}");
    assert!(page.contains(".SH KEYS"), "{page}");
    assert!(page.contains("P2PMUX_PANE_ID"), "{page}");
    assert!(page.contains("config.toml"), "{page}");
    assert!(page.contains("p2pmux attach"), "{page}");
}

#[test]
fn create_rejects_a_bad_session_name_before_the_trust_warning() {
    for name in ["MyProj", "my_proj", "with space", "café"] {
        let output = run(&["create", "--name", "box", "--session-name", name]);
        assert!(!output.status.success(), "{name}");
        let stdout = String::from_utf8(output.stdout).expect("utf-8");
        let stderr = String::from_utf8(output.stderr).expect("utf-8");
        assert!(!stdout.contains("TRUST WARNING"), "{name}: {stdout}");
        assert!(
            stderr.contains(&format!("invalid session name '{name}'")),
            "{name}: {stderr}"
        );
        assert!(stderr.contains("lowercase"), "{name}: {stderr}");
    }
}

/// Issue #150: two live sessions could share a name, and then `attach`, `kill`
/// and `rename` all took whichever was listed first.
/// Issue #173: a directory p2pmux could not use was `Permission denied (os error 13)`, after a
/// page of trust warning, with nothing about which of three directories it was.
#[test]
fn a_directory_that_cannot_be_used_is_named_before_anything_else_is_said() {
    let home = temporary_cache_home();
    fs::create_dir_all(&home).expect("home");
    let blocked = home.join("blocked");
    fs::write(&blocked, "a file, so nothing can be created under it").expect("file");
    let deep = home.join("d".repeat(120));
    let mut cases = vec![("XDG_CONFIG_HOME", &blocked, "config directory")];
    if !cfg!(target_os = "macos") {
        cases.push(("XDG_STATE_HOME", &blocked, "session directory"));
        cases.push(("XDG_RUNTIME_DIR", &blocked, "socket directory"));
        cases.push(("XDG_RUNTIME_DIR", &deep, "too deep"));
    }
    for (variable, value, problem) in cases {
        for command in [
            &["join", "p2pmux-v3:x", "--name", "box"][..],
            &["create", "--name", "box", "--session-name", "s"],
            &["pair"],
            &[],
            &["doctor"],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
                .args(command)
                .env("HOME", &home)
                .env_remove("XDG_STATE_HOME")
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_RUNTIME_DIR")
                .env(variable, value)
                .env_remove("P2PMUX_PANE_ID")
                .env_remove("P2PMUX_SOCK")
                .output()
                .expect("p2pmux binary should run");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(said.contains(problem), "{variable} {command:?}: {said}");
            assert!(said.contains(variable), "{variable} {command:?}: {said}");
            assert!(
                said.contains(value.to_str().expect("UTF-8")),
                "{variable} {command:?}: {said}"
            );
            assert!(!said.contains("TRUST WARNING"), "{variable}: {said}");
        }
    }
    fs::remove_dir_all(home).expect("remove home");
}

#[test]
fn create_refuses_a_name_a_live_session_already_has() {
    let session = FakeSession::hosted("work");
    let output = run_with_home(
        session.home(),
        &["create", "--name", "box", "--session-name", "work"],
    );
    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("utf-8");
    let stderr = String::from_utf8(output.stderr).expect("utf-8");
    assert!(!stdout.contains("TRUST WARNING"), "{stdout}");
    assert!(
        stderr.contains("a session named work is already running here"),
        "{stderr}"
    );
    assert!(stderr.contains("p2pmux attach work"), "{stderr}");
}

#[test]
fn completions_hide_internal_commands() {
    let home = temporary_cache_home();
    fs::create_dir_all(&home).expect("temp home");
    let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(["--", "p2pmux", ""])
        .env("COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", "1")
        .env("_CLAP_IFS", "\n")
        .env("HOME", &home)
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("P2PMUX_PANE_ID")
        .env_remove("P2PMUX_SOCK")
        .output()
        .expect("p2pmux binary should run");
    let _ = fs::remove_dir_all(&home);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).expect("utf-8");
    let words: Vec<&str> = text.lines().collect();
    assert!(words.contains(&"attach"), "{words:?}");
    assert!(words.contains(&"list"), "{words:?}");
    assert!(!words.contains(&"__node"), "{words:?}");
    assert!(!words.contains(&"enroll"), "{words:?}");
    assert!(!words.contains(&"man"), "{words:?}");
}

#[test]
fn completions_offer_sessions_and_machines() {
    let sessions = FakeSession::hosted("alpha-one");
    let config = sessions.home().join(".config/p2pmux");
    fs::create_dir_all(&config).expect("config dir");
    fs::write(config.join("config.toml"), "display_name = \"laptop\"\n").expect("config");
    fs::write(
        config.join("pairing.toml"),
        "[[machine]]\nname = \"droplet\"\n",
    )
    .expect("pairing");

    let session_names = complete_with_home(sessions.home(), &["p2pmux", "ctl", "--session", ""], 3);
    assert!(
        session_names.lines().any(|line| line == "alpha-one"),
        "{session_names}"
    );

    let machines = complete_with_home(
        sessions.home(),
        &["p2pmux", "ctl", "spawn", "--machine", ""],
        4,
    );
    assert!(machines.lines().any(|line| line == "laptop"), "{machines}");
    assert!(machines.lines().any(|line| line == "droplet"), "{machines}");

    let unpaired = complete_with_home(sessions.home(), &["p2pmux", "unpair", ""], 2);
    assert!(unpaired.lines().any(|line| line == "droplet"), "{unpaired}");
    assert!(!unpaired.lines().any(|line| line == "laptop"), "{unpaired}");
}

/// Issue #216: these took a value from a known set and offered nothing.
#[test]
fn completions_offer_config_keys_and_allowed_commands() {
    let home = temporary_cache_home();
    let config = home.join(".config/p2pmux");
    fs::create_dir_all(&config).expect("config dir");
    fs::write(
        config.join("pairing.toml"),
        "accepts_work = true\n\n[work]\nallow = [\"claude\", \"hermes chat\"]\n",
    )
    .expect("pairing");
    for words in [
        ["p2pmux", "config", "get", ""],
        ["p2pmux", "config", "set", ""],
    ] {
        let keys = complete_with_home(&home, &words, 3);
        assert!(keys.lines().any(|line| line == "name"), "{words:?}: {keys}");
    }
    let denied = complete_with_home(&home, &["p2pmux", "work", "deny", ""], 3);
    assert!(denied.lines().any(|line| line == "claude"), "{denied}");
    assert!(
        denied.lines().any(|line| line.contains("hermes")),
        "{denied}"
    );
    let _ = fs::remove_dir_all(home);
}

/// Issues #159 and #216: a blank help column, on the flags people mix up most.
#[test]
fn every_argument_and_subcommand_says_what_it_is() {
    fn undescribed(command: &clap::Command, path: &str, found: &mut Vec<String>) {
        for argument in command.get_arguments() {
            if !argument.is_hide_set() && argument.get_help().is_none() {
                found.push(format!("{path} <{}>", argument.get_id()));
            }
        }
        for subcommand in command.get_subcommands() {
            if subcommand.is_hide_set() {
                continue;
            }
            let path = format!("{path} {}", subcommand.get_name());
            if subcommand.get_about().is_none() {
                found.push(path.clone());
            }
            undescribed(subcommand, &path, found);
        }
    }
    let mut found = Vec::new();
    undescribed(&p2pmux::cli::command(), "p2pmux", &mut found);
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn an_unset_name_is_said_so_without_being_mistaken_for_one() {
    let home = temporary_cache_home();
    let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(["config", "get", "name"])
        .env("HOME", &home)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("p2pmux binary should run");
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("config set name"),
        "{output:?}"
    );
    let _ = fs::remove_dir_all(home);
}

fn complete_with_home(home: &Path, words: &[&str], index: usize) -> String {
    let mut args = vec!["--"];
    args.extend_from_slice(words);
    let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
        .args(&args)
        .env("COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", index.to_string())
        .env("_CLAP_IFS", "\n")
        .env("HOME", home)
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("P2PMUX_PANE_ID")
        .env_remove("P2PMUX_SOCK")
        .output()
        .expect("p2pmux binary should run");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).expect("utf-8")
}

#[test]
fn ctl_help_names_the_machine_the_command_and_the_agent() {
    let spawn = run(&["ctl", "spawn", "--help"]);
    assert!(spawn.status.success());
    let spawn = String::from_utf8(spawn.stdout).expect("utf-8");
    assert!(spawn.contains("ctl machines"), "{spawn}");
    assert!(spawn.contains("login shell"), "{spawn}");

    let focus = run(&["ctl", "focus", "--help"]);
    assert!(focus.status.success());
    let focus = String::from_utf8(focus.stdout).expect("utf-8");
    assert!(focus.contains("ctl agents"), "{focus}");
}

#[test]
fn commands_that_open_the_tui_explain_themselves_without_a_terminal() {
    let home = temporary_cache_home();
    fs::create_dir_all(&home).expect("temp home");
    let session = FakeSession::hosted("lisbon");
    let ticket = session.ticket.clone().expect("hosted sessions carry one");
    for (args, command) in [
        (vec![], "p2pmux"),
        (vec!["local"], "p2pmux local"),
        (vec!["attach"], "p2pmux attach"),
        (vec!["create", "--name", "box"], "p2pmux create"),
        (vec!["--resume"], "p2pmux --resume"),
    ] {
        let output = run_without_a_terminal(&home, &args);
        assert!(!output.status.success(), "{args:?}");
        let stdout = String::from_utf8(output.stdout).expect("utf-8");
        let stderr = String::from_utf8(output.stderr).expect("utf-8");
        assert!(
            stderr.contains(&format!(
                "`{command}` needs a terminal; run it from an interactive shell, or `ssh -t`"
            )),
            "{args:?} stderr: {stderr}"
        );
        assert!(
            !stderr.contains("No such device or address"),
            "{args:?}: {stderr}"
        );
        assert!(!stdout.contains("TRUST WARNING"), "{args:?}: {stdout}");
    }
    let output = run_without_a_terminal(session.home(), &["join", &ticket]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("utf-8");
    assert!(
        stderr.contains(
            "`p2pmux join` needs a terminal; run it from an interactive shell, or `ssh -t`"
        ),
        "join stderr: {stderr}"
    );
    assert!(
        !stderr.contains("No such device or address"),
        "join: {stderr}"
    );
}

#[test]
fn help_fails_when_stdout_cannot_take_it() {
    if !Path::new("/dev/full").exists() {
        return;
    }
    for args in [&["--help"][..], &["ctl", "spawn", "--help"][..]] {
        let full = fs::File::options()
            .write(true)
            .open("/dev/full")
            .expect("/dev/full");
        let output = Command::new(env!("CARGO_BIN_EXE_p2pmux"))
            .args(args)
            .stdout(Stdio::from(full))
            .stderr(Stdio::piped())
            .env_remove("P2PMUX_PANE_ID")
            .env_remove("P2PMUX_SOCK")
            .output()
            .expect("p2pmux binary should run");
        assert!(!output.status.success(), "{args:?} {output:?}");
        let stderr = String::from_utf8(output.stderr).expect("utf-8");
        assert!(
            stderr.contains("No space left on device"),
            "{args:?}: {stderr}"
        );
    }
}

/// Issue #213: only `--help` survived this. Everything else panicked and exited 101.
#[test]
fn no_command_panics_when_its_output_cannot_be_written() {
    if !Path::new("/dev/full").exists() {
        return;
    }
    let full = || {
        fs::File::options()
            .write(true)
            .open("/dev/full")
            .expect("/dev/full")
    };
    let home = temporary_cache_home();
    let run = |args: &[&str], stdout: Stdio, stderr: Stdio| {
        Command::new(env!("CARGO_BIN_EXE_p2pmux"))
            .args(args)
            .stdout(stdout)
            .stderr(stderr)
            .env("HOME", &home)
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("P2PMUX_PANE_ID")
            .env_remove("P2PMUX_SOCK")
            .output()
            .expect("p2pmux binary should run")
    };
    for args in [
        &["--version"][..],
        &["version"],
        &["list"],
        &["machines"],
        &["doctor"],
        &["telemetry", "show"],
        &["work"],
    ] {
        let output = run(args, Stdio::from(full()), Stdio::piped());
        assert_eq!(output.status.code(), Some(1), "{args:?} {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Error: No space left on device"),
            "{args:?}: {stderr}"
        );
    }
    for (args, code) in [
        (&["bogus"][..], 2),
        (&["ctl", "--session", "nosuch", "agents"], 1),
    ] {
        let output = run(args, Stdio::piped(), Stdio::from(full()));
        assert_eq!(output.status.code(), Some(code), "{args:?} {output:?}");
    }
    let _ = fs::remove_dir_all(home);
}

#[test]
fn version_help_is_user_facing_and_not_on_every_command() {
    let top = run(&["--help"]);
    assert!(top.status.success());
    let top = String::from_utf8(top.stdout).expect("utf-8");
    assert!(top.contains("Print version"), "{top}");
    assert!(!top.contains("built-in"), "{top}");

    let attach = run(&["attach", "--help"]);
    assert!(attach.status.success());
    let attach = String::from_utf8(attach.stdout).expect("utf-8");
    assert!(!attach.contains("--version"), "{attach}");
    assert!(!attach.contains("Spike"), "{attach}");
}

fn temporary_cache_home() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_nanos();
    let sequence = TEMPORARY_CACHE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "p2pmux-cli-test-{}-{nonce}-{sequence}",
        std::process::id()
    ))
}

/// Issue #155: a typo in the code renamed this machine and then failed, in words about a
/// panel the person pairing had never seen.
#[test]
fn a_pairing_that_fails_on_its_code_changes_nothing() {
    let home = temporary_cache_home();
    assert!(
        run_with_home(&home, &["config", "set", "name", "laptop"])
            .status
            .success()
    );
    for (code, problem) in [
        ("garbage", "that is not a pairing code"),
        ("p2pmux-enrol-v1:AAAA", "incomplete or damaged"),
    ] {
        let output = run_with_home(&home, &["pair", code, "--name", "typo", "--no-accept-work"]);
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).expect("UTF-8");
        assert!(stderr.contains(problem), "{stderr}");
        assert!(!stderr.contains("Ctrl+S"), "{stderr}");
        let stdout = String::from_utf8(output.stdout).expect("UTF-8");
        assert!(!stdout.contains("TRUST WARNING"), "{stdout}");
        let name = run_with_home(&home, &["config", "get", "name"]);
        assert_eq!(String::from_utf8_lossy(&name.stdout).trim(), "laptop");
    }
    fs::remove_dir_all(home).expect("remove home");
}

/// Issue #156: names were cut to eleven characters, so two droplets were one row printed twice
/// and the listed name was refused by the command that takes it.
#[test]
fn a_machine_is_listed_by_the_name_unpair_takes() {
    let home = temporary_cache_home();
    let config = home.join(".config/p2pmux");
    fs::create_dir_all(&config).expect("config directory");
    let names = [
        "p2pmux-daily-20261019-091306",
        "p2pmux-daily-20261019-101522",
    ];
    let record = names
        .iter()
        .map(|name| format!("[[machine]]\nname = \"{name}\"\n"))
        .collect::<String>();
    fs::write(config.join("pairing.toml"), record).expect("pairing record");

    let listed = run_with_home(&home, &["machines"]);
    let listed = String::from_utf8(listed.stdout).expect("UTF-8");
    for name in names {
        assert!(listed.contains(name), "{listed}");
    }
    let heading = listed.lines().next().expect("heading");
    let row = listed
        .lines()
        .find(|line| line.starts_with(names[0]))
        .expect("row");
    assert_eq!(heading.find("STATUS"), row.find("asleep"), "{listed}");

    let refused = run_with_home(&home, &["unpair", "p2pmux-dai"]);
    assert!(!refused.status.success());
    let refused = String::from_utf8(refused.stderr).expect("UTF-8");
    assert!(
        names.iter().all(|name| refused.contains(name)),
        "it should say which names there are: {refused}"
    );
    assert!(run_with_home(&home, &["unpair", names[1]]).status.success());
    fs::remove_dir_all(home).expect("remove home");
}
