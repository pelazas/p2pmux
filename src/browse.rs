//! Scrolling back: the histories an attached client is looking through.
//!
//! A browse session starts when a pane is first scrolled and holds that pane's history as it was
//! at that moment, so reading it is not disturbed by what the pane prints next. A pane on this
//! machine is copied whole. One on another machine is fetched as far as the client scrolls and a
//! little further, so only the first notch waits for the network.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use crate::{
    local_ipc::NodeMessage,
    screen::FrozenHistory,
    session::{HistoryPages, RemoteHistory},
};

/// Old sessions are let go past this many. A client still on one is told to scroll again.
const MAX_SESSIONS: usize = 8;

/// How many rows past the one on screen are fetched from another machine.
const READ_AHEAD: u64 = 1_500;

/// How long another machine has to answer before the wait is given up.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a scrollback query came back with nothing, in the words the footer will
/// show — one per cause, because the person reading it is looking at exactly
/// one pane and only one of these is true of it.
///
/// There is deliberately no string for a pane that simply has no history yet.
/// Nothing has scrolled off a shell that has just started, the wheel has
/// nowhere to go, and an error about remote panes and expired sessions is three
/// guesses at a pane the node can see perfectly well.
pub(crate) const EXPIRED: &str = "that scrollback expired — scroll again";
const ALTERNATE_SCREEN: &str = "a full-screen program owns this pane";
const NOT_CONNECTED: &str = "that pane's machine is not connected";
const TOO_OLD: &str = "that pane's machine needs a newer p2pmux";
const NO_ANSWER: &str = "that pane's machine did not answer — try again";

/// Every one of them, for the checks on what fits in the footer.
pub(crate) const REASONS: [&str; 5] =
    [EXPIRED, ALTERNATE_SCREEN, NOT_CONNECTED, TOO_OLD, NO_ANSWER];

/// What a pane has to scroll back through.
pub(crate) enum PaneHistory {
    /// On this machine. Boxed because the other answers are a word or two.
    Here(Box<FrozenHistory>),
    Elsewhere(HistoryPages),
    /// Nothing, and why if that is worth saying.
    None(Option<&'static str>),
}

impl PaneHistory {
    /// Nothing has scrolled off this pane yet.
    pub(crate) const EMPTY: Self = Self::None(None);
    /// A full-screen program owns the pane, and its screen is not scrollback.
    pub(crate) const ALTERNATE_SCREEN: Self = Self::None(Some(ALTERNATE_SCREEN));
    /// There is no connection to the pane's machine yet, or any more.
    pub(crate) const NOT_CONNECTED: Self = Self::None(Some(NOT_CONNECTED));
    /// The pane's machine runs a version from before this was possible.
    pub(crate) const TOO_OLD: Self = Self::None(Some(TOO_OLD));
}

/// A question from the client that the rows have not arrived for yet.
#[derive(Clone, Copy)]
struct Waiting {
    request_id: u64,
    offset: u64,
    since: Instant,
}

/// The screen asked for.
struct View {
    total_rows: u64,
    offset: u64,
    snapshot: Vec<u8>,
}

/// That, or why there is none, if that is worth saying.
type Answer = Result<View, Option<&'static str>>;

struct Session {
    pane_id: u64,
    history: FrozenHistory,
    source: Option<RemoteHistory>,
    waiting: Option<Waiting>,
}

impl Session {
    /// The answer to `waiting`, once there is one.
    fn answer(&mut self, now: Instant) -> Option<Answer> {
        let waiting = self.waiting?;
        if self.history.reaches(waiting.offset) {
            self.waiting = None;
            let total_rows = self.history.total_rows();
            if total_rows == 0 {
                return Some(Err(None));
            }
            let offset = waiting.offset.min(total_rows);
            return Some(Ok(View {
                total_rows,
                offset,
                snapshot: self.history.viewport(offset),
            }));
        }
        let ended = self.source.as_ref().is_none_or(RemoteHistory::ended);
        if ended || now.saturating_duration_since(waiting.since) >= ANSWER_TIMEOUT {
            self.waiting = None;
            return Some(Err(Some(NO_ANSWER)));
        }
        None
    }

    /// Take what arrived since the last look.
    fn receive(&mut self) {
        if let Some(source) = &mut self.source {
            while let Some(page) = source.next_page() {
                self.history.prepend(page);
            }
        }
    }
}

/// The browse sessions of one client, by the id it knows each by.
#[derive(Default)]
pub(crate) struct Browsing {
    sessions: BTreeMap<u64, Session>,
    last_id: u64,
}

impl Browsing {
    /// Answer a client that wants `pane_id` scrolled back `offset` rows.
    ///
    /// `None` when the rows are on their way; [`Self::poll`] has the answer once they are here.
    pub(crate) fn query(
        &mut self,
        pane_id: u64,
        history_id: Option<u64>,
        offset: u64,
        request_id: u64,
        open: impl FnOnce() -> PaneHistory,
    ) -> Option<NodeMessage> {
        let now = Instant::now();
        let id = match history_id {
            Some(id) => {
                if self
                    .sessions
                    .get(&id)
                    .is_none_or(|session| session.pane_id != pane_id)
                {
                    return Some(window(pane_id, request_id, id, Err(Some(EXPIRED))));
                }
                id
            }
            None => {
                if self.sessions.len() >= MAX_SESSIONS {
                    self.sessions.clear();
                }
                self.sessions
                    .retain(|_, session| session.pane_id != pane_id);
                self.last_id = self.last_id.wrapping_add(1).max(1);
                let id = self.last_id;
                let (history, source) = match open() {
                    PaneHistory::Here(history) => (*history, None),
                    PaneHistory::Elsewhere(pages) => {
                        let source = pages.fetch(offset.saturating_add(READ_AHEAD));
                        (FrozenHistory::empty(), Some(source))
                    }
                    PaneHistory::None(reason) => {
                        return Some(window(pane_id, request_id, id, Err(reason)));
                    }
                };
                self.sessions.insert(
                    id,
                    Session {
                        pane_id,
                        history,
                        source,
                        waiting: None,
                    },
                );
                id
            }
        };
        let session = self.sessions.get_mut(&id)?;
        if let Some(source) = &session.source {
            source.want(offset.saturating_add(READ_AHEAD), READ_AHEAD / 2);
        }
        session.waiting = Some(Waiting {
            request_id,
            offset,
            since: now,
        });
        self.settle(id, now)
    }

    /// Whatever can be answered now that could not be when it was asked.
    pub(crate) fn poll(&mut self) -> Vec<NodeMessage> {
        let now = Instant::now();
        let ids: Vec<_> = self.sessions.keys().copied().collect();
        ids.into_iter()
            .filter_map(|id| self.settle(id, now))
            .collect()
    }

    fn settle(&mut self, id: u64, now: Instant) -> Option<NodeMessage> {
        let session = self.sessions.get_mut(&id)?;
        session.receive();
        let request_id = session.waiting?.request_id;
        let answer = session.answer(now)?;
        let pane_id = session.pane_id;
        if answer.is_err() {
            self.sessions.remove(&id);
        }
        Some(window(pane_id, request_id, id, answer))
    }

    /// The history `pane_id` is being browsed in, which is what a copy from it has to read.
    pub(crate) fn history_of(&self, pane_id: u64) -> Option<&FrozenHistory> {
        self.sessions
            .values()
            .find(|session| session.pane_id == pane_id)
            .map(|session| &session.history)
    }

    pub(crate) fn clear(&mut self) {
        self.sessions.clear();
    }
}

fn window(pane_id: u64, request_id: u64, history_id: u64, answer: Answer) -> NodeMessage {
    let (view, unavailable) = match answer {
        Ok(view) => (Some(view), None),
        Err(reason) => (None, reason.map(String::from)),
    };
    NodeMessage::ScrollbackWindow {
        pane_id,
        request_id,
        history_id,
        total_rows: view.as_ref().map_or(0, |view| view.total_rows),
        offset: view.as_ref().map_or(0, |view| view.offset),
        snapshot: view.map(|view| view.snapshot),
        unavailable,
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::{
        lease::LeaseState,
        protocol::{Input, PaneDescriptor},
        screen::{GuestScreen, HostScreen},
        session::{
            GuestEvent, GuestPane, HostControlEvent, HostPaneChannels, PaneServer, pane_wire_id,
            subscribe_pane,
        },
        transport::{ALPN, Transport},
    };

    async fn machine() -> Transport {
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("localhost address")
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .expect("bind");
        Transport::from_endpoint(endpoint)
    }

    /// A pane on one machine, and another machine watching it.
    struct Pair {
        host: Transport,
        screen: HostScreen,
        control_rx: mpsc::Receiver<HostControlEvent>,
        guest: GuestPane,
        _channels: (
            watch::Sender<crate::screen::ScreenFrame>,
            watch::Sender<LeaseState>,
        ),
    }

    impl Pair {
        async fn new(lines: usize) -> Self {
            let (host, viewer) = (machine().await, machine().await);
            let mut screen = HostScreen::new(6, 40).expect("screen");
            for index in 0..lines {
                // Short, so that a page holds more rows than one request asks for.
                let line = format!("line {index}\r\n");
                screen.process_pty(line.as_bytes()).expect("output");
            }
            let host_id = host.endpoint_id().as_bytes().to_vec();
            let server = PaneServer::new(host.clone(), b"session".to_vec()).expect("server");
            let viewer_id = viewer.endpoint_id().as_bytes().to_vec();
            server
                .add_member(viewer_id, viewer.endpoint_addr())
                .expect("member");
            let descriptor = PaneDescriptor {
                pane_id: 3,
                host_peer_id: host_id.clone(),
                grid_rows: 6,
                grid_cols: 40,
                title: None,
                locked: false,
                exited: false,
            };
            let (screen_tx, screen_rx) = watch::channel(screen.current_frame().clone());
            let (lease_tx, lease_rx) = watch::channel(LeaseState {
                controller_peer_id: Vec::new(),
                epoch: 1,
                last_activity: Instant::now(),
            });
            let (control_tx, control_rx) = mpsc::channel(8);
            server
                .register_pane(
                    descriptor.clone(),
                    HostPaneChannels {
                        pane_id: pane_wire_id(3),
                        host_peer_id: host_id,
                        screen_rx,
                        lease_rx,
                        control_tx,
                    },
                )
                .expect("pane");
            tokio::spawn(async move { server.accept_one().await });
            let guest = subscribe_pane(
                viewer,
                b"session".to_vec(),
                host.endpoint_addr(),
                descriptor,
            )
            .await
            .expect("subscribe");
            Self {
                host,
                screen,
                control_rx,
                guest,
                _channels: (screen_tx, lease_tx),
            }
        }

        /// Run the host until `browsing` has an answer, and say how often it was asked.
        async fn answer(&mut self, browsing: &mut Browsing) -> (NodeMessage, usize) {
            let mut asked = 0;
            for _ in 0..1_000 {
                while let Ok(event) = self.control_rx.try_recv() {
                    if let HostControlEvent::ReadHistory { reply } = event {
                        asked += 1;
                        let _ = reply.send(Box::new(self.screen.freeze()));
                    }
                }
                if let Some(answer) = browsing.poll().pop() {
                    return (answer, asked);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("no answer");
        }

        fn open(&self) -> PaneHistory {
            PaneHistory::Elsewhere(self.guest.history_pages())
        }
    }

    /// The history id, and the text on screen.
    fn shown(answer: NodeMessage) -> (u64, String) {
        let NodeMessage::ScrollbackWindow {
            history_id,
            snapshot: Some(snapshot),
            unavailable: None,
            ..
        } = answer
        else {
            panic!("no window: {answer:?}");
        };
        let mut screen = GuestScreen::new();
        screen.apply_snapshot(1, &snapshot).expect("snapshot");
        (history_id, screen.screen().expect("screen").contents())
    }

    fn unavailable(answer: NodeMessage) -> Option<String> {
        match answer {
            NodeMessage::ScrollbackWindow {
                snapshot: None,
                unavailable,
                ..
            } => unavailable,
            other => panic!("expected no window: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pane_on_another_machine_scrolls_back_to_its_first_line() {
        let mut pair = Pair::new(9_000).await;
        let mut browsing = Browsing::default();
        assert!(
            browsing.query(3, None, 3, 1, || pair.open()).is_none(),
            "nothing is here before the network has been asked"
        );
        let (answer, asked) = pair.answer(&mut browsing).await;
        let (id, text) = shown(answer);
        assert_eq!(text, pair.screen.view_at(3).contents());
        assert_eq!(asked, 1);

        // What is printed from here on does not move what is being read.
        let before = pair.screen.freeze();
        pair.screen.process_pty(b"new\r\nnew\r\n").expect("output");
        for (request, offset) in [(2, 40), (3, 1_200)] {
            let answer = match browsing.query(3, Some(id), offset, request, || unreachable!()) {
                Some(answer) => answer,
                None => pair.answer(&mut browsing).await.0,
            };
            assert_eq!(shown(answer).1, before.view_at(offset as usize).contents());
        }

        // All the way, in one jump.
        let top = before.total_rows();
        let first = match browsing.query(3, Some(id), top, 4, || unreachable!()) {
            Some(answer) => answer,
            None => {
                let (answer, asked) = pair.answer(&mut browsing).await;
                assert_eq!(asked, 0, "one copy serves the whole look back");
                answer
            }
        };
        assert!(shown(first).1.starts_with("line 0\n"));
        assert!(browsing.history_of(3).is_some(), "a copy reads from it");

        // A second look starts from now.
        assert!(browsing.query(3, None, 1, 5, || pair.open()).is_none());
        let (answer, asked) = pair.answer(&mut browsing).await;
        assert_eq!(asked, 1);
        assert!(shown(answer).1.contains("new"));
    }

    /// Notch by notch, so that every request for more is made with most of it already here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_scroll_reaches_the_first_line_too() {
        let mut pair = Pair::new(9_000).await;
        let whole = pair.screen.freeze();
        let mut browsing = Browsing::default();
        let mut id = None;
        for offset in (3..whole.total_rows() + 25).step_by(25) {
            let asked = browsing.query(3, id, offset, offset, || pair.open());
            let answer = match asked {
                Some(answer) => answer,
                None => pair.answer(&mut browsing).await.0,
            };
            let (history_id, text) = shown(answer);
            id = Some(history_id);
            if offset % 500 == 3 {
                assert_eq!(text, whole.view_at(offset as usize).contents(), "{offset}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scrolling_back_does_not_get_in_the_way_of_typing() {
        let mut pair = Pair::new(500).await;
        let mut browsing = Browsing::default();
        browsing.query(3, None, 3, 1, || pair.open());
        pair.answer(&mut browsing).await;
        pair.guest
            .controls
            .try_input(1, b"ls".to_vec())
            .expect("input");
        let event = tokio::time::timeout(Duration::from_secs(5), pair.control_rx.recv()).await;
        assert!(
            matches!(
                event,
                Ok(Some(HostControlEvent::Input { input: Input { ref data, .. }, .. })) if data == b"ls"
            ),
            "{event:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pane_with_nothing_to_scroll_to_says_nothing() {
        let mut pair = Pair::new(1).await;
        let mut browsing = Browsing::default();
        browsing.query(3, None, 3, 1, || pair.open());
        let (answer, _) = pair.answer(&mut browsing).await;
        assert_eq!(unavailable(answer), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machine_that_goes_away_is_said_to_have() {
        let mut pair = Pair::new(500).await;
        // A host says it can do this in the first thing it sends.
        loop {
            if let Some(GuestEvent::ScreenSnapshot(snapshot)) = pair.guest.events.recv().await {
                assert!(snapshot.serves_history);
                break;
            }
        }
        let mut browsing = Browsing::default();
        browsing.query(3, None, 3, 1, || pair.open());
        pair.host.close().await;
        let (answer, _) = pair.answer(&mut browsing).await;
        assert_eq!(unavailable(answer).as_deref(), Some(NO_ANSWER));
        assert!(browsing.history_of(3).is_none());
    }

    #[test]
    fn a_session_the_node_let_go_of_is_expired() {
        let mut browsing = Browsing::default();
        let answer = browsing.query(3, Some(7), 1, 1, || unreachable!());
        assert_eq!(
            unavailable(answer.expect("at once")).as_deref(),
            Some(EXPIRED)
        );
    }
}
