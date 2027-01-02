//! The blocking terminal runtime that owns a shared layout: its panes, its
//! control channel, and the loop that drives them.
//!
//! The inherent impl is split by concern across this module's files.

mod ctl;
mod failover;
mod forward;
mod layout;
mod node;
mod run;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    error::Error,
    io,
    time::{Duration, Instant},
};

use iroh::EndpointAddr;
use ratatui::layout::Rect;

use crate::{
    layout::{LayoutSnapshot, PaneId},
    protocol::{AgentRoster, AgentRosterEntry, PaneDescriptor, Presence},
    session::{
        GuestPane, PaneLayoutReconciler, PaneServer, SharedLayoutHost, SharedLayoutMember,
        layout_snapshot_from_state,
    },
    ticket::JoinTicket,
    transport::Transport,
    tui::{
        Invite, MultiPaneTui,
        pane::{
            control::{PendingCreate, RemoteSubscriptionState, SharedControl},
            local::{AgentSamplingWorker, SharedLocalPane},
            remote::SharedRemotePane,
        },
    },
};

/// What this node knows about its client's zoom.
#[derive(Default)]
pub(in crate::tui) struct NodeZoom {
    pub(in crate::tui) pane: Option<PaneId>,
    /// Whether nobody else is looking at the zoomed pane's tab, so that its
    /// terminal may have the whole screen.
    pub(in crate::tui) alone: bool,
    /// What `status` says about a zoom that is only a view, while it says so.
    pub(in crate::tui) notice: Option<String>,
}

/// Blocking terminal runtime for the shared layout. Network tasks keep streams independent while
/// this loop only drains ready channels and renders the current fixed grids.
pub struct SharedLayoutRuntime {
    pub(in crate::tui) tui: MultiPaneTui,
    pub(in crate::tui) control: SharedControl,
    pub(in crate::tui) panes: PaneServer,
    pub(in crate::tui) reconciler: PaneLayoutReconciler,
    pub(in crate::tui) transport: Transport,
    pub(in crate::tui) session_id: Vec<u8>,
    pub(in crate::tui) runtime: tokio::runtime::Handle,
    pub(in crate::tui) local: BTreeMap<PaneId, SharedLocalPane>,
    pub(in crate::tui) remote: BTreeMap<PaneId, SharedRemotePane>,
    pub(in crate::tui) remote_descriptors: BTreeMap<PaneId, (EndpointAddr, PaneDescriptor)>,
    pub(in crate::tui) subscriptions: RemoteSubscriptionState,
    pub(in crate::tui) retry_tick: u64,
    pub(in crate::tui) subscription_tx:
        tokio::sync::mpsc::UnboundedSender<(PaneId, Result<GuestPane, String>)>,
    pub(in crate::tui) subscription_rx:
        tokio::sync::mpsc::UnboundedReceiver<(PaneId, Result<GuestPane, String>)>,
    pub(in crate::tui) pending_create: Option<PendingCreate>,
    /// The pane the attached client has zoomed.
    pub(in crate::tui) zoom: NodeZoom,
    /// The attached client's whole screen, as it last reported it.
    pub(in crate::tui) viewport: Option<Rect>,
    /// The pane whose refused input `status` is about, and what it says.
    pub(in crate::tui) refused_input: Option<(PaneId, String)>,
    pub(in crate::tui) ctl_waiting: BTreeSet<u64>,
    pub(in crate::tui) ctl_results: BTreeMap<u64, Result<u64, String>>,
    /// A terminal another machine of yours asked for here, waiting for the
    /// person at this machine to say yes.
    ///
    /// Held rather than queued: the coordinator allows one reservation at a
    /// time, so an unanswered request expires on its own after thirty seconds
    /// and nothing is granted by default. That is the whole safety property —
    /// silence is a refusal.
    pub(in crate::tui) pending_remote: Option<(crate::protocol::PaneReservation, PendingCreate)>,
    pub(in crate::tui) provisional: BTreeMap<u64, PaneId>,
    pub(in crate::tui) pending_locks: BTreeMap<u64, (PaneId, bool)>,
    pub(in crate::tui) pending_exits: BTreeMap<PaneId, u64>,
    pub(in crate::tui) next_request_id: u64,
    pub(in crate::tui) status: String,
    pub(in crate::tui) copied_lines: Option<usize>,
    pub(in crate::tui) footer_notice: Option<String>,
    pub(in crate::tui) invite: Invite,
    pub(in crate::tui) share_notice: Option<String>,
    pub(in crate::tui) agent_sampler: AgentSamplingWorker,
    pub(in crate::tui) agent_rosters: BTreeMap<Vec<u8>, AgentRoster>,
    pub(in crate::tui) agent_roster_generation: u64,
    pub(in crate::tui) last_local_agent_entries: Vec<AgentRosterEntry>,
    /// Agents running on this machine outside every pane — a bot under systemd,
    /// something left in a stray tmux.
    ///
    /// Refreshed by the same process scan the panes use, because it is the same
    /// scan: the only difference is which processes it is asked about.
    pub(in crate::tui) loose_agents: Vec<crate::agent_detect::LooseAgent>,
    /// The p2pmux nodes on this machine, keyed by their pid: what each session
    /// is called, and which shared session it is in.
    ///
    /// Cached because the scan runs on a redraw path and reading the session
    /// store is file IO. Refreshed only when a loose agent turns up under a
    /// node this map has never heard of, which happens when a session starts
    /// and then not again.
    pub(in crate::tui) session_records: HashMap<u32, crate::session_store::LocalSession>,
    /// Whether [`Self::session_records`] has ever been read from disk.
    ///
    /// An empty map is ambiguous -- it means both "no other session on this
    /// machine" and "never looked" -- and the difference decides whether a
    /// loose agent with no enclosing node is genuinely outside p2pmux or merely
    /// unrecognised. See `name_their_sessions`.
    pub(in crate::tui) session_records_loaded: bool,
    /// When [`Self::session_records`] was last read from disk, so that an agent
    /// whose node nothing here recognises can ask again without asking on every
    /// frame. See `name_their_sessions`.
    pub(in crate::tui) session_records_read_at: Option<Instant>,
    /// Whether this node has told the session it belongs to a fleet. See
    /// `announce_fleet_membership`.
    pub(in crate::tui) announced_fleet_membership: bool,
    /// When this node last acted on each invitation it was sent.
    ///
    /// Invitations are re-announced for as long as both machines are up, which
    /// is what lets a machine that was asleep hear about a session started
    /// while it was. Acting on every announcement is a different thing: an
    /// invitation this machine cannot follow — a session whose coordinator has
    /// gone, one it is refused by — was retried every couple of seconds
    /// forever. See `consider_fleet_invite`.
    pub(in crate::tui) considered_fleet_invites: HashMap<String, Instant>,
    pub(in crate::tui) next_agent_roster_heartbeat: Instant,
    pub(in crate::tui) last_agent_overlay_animation: Instant,
    pub(in crate::tui) presence_generation: u64,
    pub(in crate::tui) last_local_presence: Option<Presence>,
    /// Whether a terminal is attached to this node right now.
    ///
    /// The one thing presence is about, and the one thing the node used to
    /// assert without checking. A machine that followed a fleet invitation has
    /// no terminal on it at all — nobody has ever looked at that session there
    /// — and claiming otherwise put its dot on somebody else's pane and lit
    /// that pane's border as watched. False until a client says hello, and
    /// false again the moment one leaves.
    pub(in crate::tui) client_attached: bool,
    pub(in crate::tui) seen_presence_epoch: u64,
    /// Highest roster generation this renderer has already applied, per host. Only the
    /// coordinator advances it: a member is handed rosters by the broadcast instead.
    pub(in crate::tui) seen_agent_generations: BTreeMap<Vec<u8>, u64>,
    pub(in crate::tui) presence: Vec<Presence>,
    /// When the coordinator stopped answering, and `None` while it is answering.
    ///
    /// A coordinator sets this too, for the mirror-image case: one whose network dropped
    /// cannot tell that from every member leaving at once, and both are the same state --
    /// this node is alone and the session may have moved on without it.
    pub(in crate::tui) coordinator_lost_at: Option<Instant>,
    /// Whether anybody has attached to this node since it became the coordinator.
    pub(in crate::tui) had_peers: bool,
    /// The name of a coordinator that left on purpose, until somebody replaces it.
    pub(in crate::tui) coordinator_left: Option<String>,
    /// Why there is no session left to be in, once that is so.
    pub(in crate::tui) ended: Option<String>,
    pub(in crate::tui) grace: Duration,
    /// The endpoint's accept loop, which serves joins on a coordinator and pane
    /// subscriptions on a member. Held here because a promotion has to swap it.
    pub(in crate::tui) accept_task:
        Option<tokio::task::JoinHandle<Result<(), crate::session::SessionError>>>,
    pub(in crate::tui) rejoin_tx: tokio::sync::mpsc::UnboundedSender<failover::Rejoin>,
    pub(in crate::tui) rejoin_rx: tokio::sync::mpsc::UnboundedReceiver<failover::Rejoin>,
    pub(in crate::tui) rejoin_in_flight: bool,
    pub(in crate::tui) rejoin_deadline: Option<Instant>,
    pub(in crate::tui) rejoin_cursor: usize,
    /// A short code this runtime published for itself, after taking the role over.
    ///
    /// The one a session starts with belongs to whoever created it; this is the replacement,
    /// and holding it here is what lets it be retired when this node stops.
    pub(in crate::tui) published_code: Option<crate::hosted_rendezvous::PublishedCode>,
    pub(in crate::tui) code_tx: tokio::sync::mpsc::UnboundedSender<PublishedInvite>,
    pub(in crate::tui) code_rx: tokio::sync::mpsc::UnboundedReceiver<PublishedInvite>,
    /// A role change the durable session record has not caught up with yet.
    ///
    /// `p2pmux ls` and `p2pmux ticket <name>` read that record out of process, so a takeover
    /// that never reached it leaves the machine advertising a ticket for an endpoint that
    /// stopped answering and a role that is no longer true.
    pub(in crate::tui) pending_role_persist: Option<RolePersist>,
    /// A session name learned from the coordinator that the node has not yet
    /// written into the finder record. The node owns that record; this only
    /// remembers that it changed.
    pub(in crate::tui) pending_session_name: Option<String>,
}

/// What the durable session record has to be updated to after a role change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RolePersist {
    pub coordinating: bool,
    pub ticket: Option<String>,
    pub join_code: Option<String>,
}

/// A ticket refreshed after discovery and its optional short code.
pub(in crate::tui) struct PublishedInvite {
    pub ticket: JoinTicket,
    pub published: Option<crate::hosted_rendezvous::PublishedCode>,
}
impl SharedLayoutRuntime {
    pub fn host(
        host: SharedLayoutHost,
        panes: PaneServer,
        snapshot: LayoutSnapshot,
        initial: SharedLocalPane,
        ticket: String,
        code: Option<String>,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, Box<dyn Error>> {
        let transport = host.transport();
        Self::new(
            SharedControl::Host(host),
            panes,
            transport,
            snapshot,
            Some(initial),
            Invite {
                ticket: Some(ticket),
                code,
                code_pending: false,
            },
            runtime,
        )
    }

    pub fn member(
        member: SharedLayoutMember,
        panes: PaneServer,
        session_id: Vec<u8>,
        snapshot: LayoutSnapshot,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, Box<dyn Error>> {
        let transport = member.transport();
        let mut value = Self::new(
            SharedControl::Member(member),
            panes,
            transport,
            snapshot,
            None,
            Invite::default(),
            runtime,
        )?;
        value.session_id = session_id;
        Ok(value)
    }

    /// Builds a member runtime from the first authoritative snapshot. Applying the state before
    /// entering raw-terminal mode both establishes the direct-pane admission roster and starts
    /// nonblocking subscriptions for panes hosted by other members.
    pub fn member_from_state(
        member: SharedLayoutMember,
        panes: PaneServer,
        session_id: Vec<u8>,
        state: crate::protocol::LayoutState,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, Box<dyn Error>> {
        let snapshot = layout_snapshot_from_state(&state)
            .map_err(|error| io::Error::other(format!("invalid layout state: {error:?}")))?;
        let mut value = Self::member(member, panes, session_id, snapshot, runtime)?;
        value.apply_layout_state(&state)?;
        Ok(value)
    }

    pub(in crate::tui) fn new(
        control: SharedControl,
        panes: PaneServer,
        transport: Transport,
        snapshot: LayoutSnapshot,
        initial: Option<SharedLocalPane>,
        invite: Invite,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self, Box<dyn Error>> {
        let (subscription_tx, subscription_rx) = tokio::sync::mpsc::unbounded_channel();
        let (rejoin_tx, rejoin_rx) = tokio::sync::mpsc::unbounded_channel();
        let (code_tx, code_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut local = BTreeMap::new();
        if let Some(initial) = initial {
            local.insert(initial.pane_id, initial);
        }
        let session_id = Vec::new();
        let reconciler = PaneLayoutReconciler::new(panes.clone());
        let mut value = Self {
            tui: MultiPaneTui::new(snapshot)
                .map_err(|error| io::Error::other(format!("invalid layout: {error:?}")))?,
            control,
            panes,
            reconciler,
            transport,
            session_id,
            runtime,
            local,
            remote: BTreeMap::new(),
            remote_descriptors: BTreeMap::new(),
            subscriptions: RemoteSubscriptionState::default(),
            retry_tick: 0,
            subscription_tx,
            subscription_rx,
            pending_create: None,
            zoom: NodeZoom::default(),
            viewport: None,
            refused_input: None,
            ctl_waiting: BTreeSet::new(),
            ctl_results: BTreeMap::new(),
            pending_remote: None,
            provisional: BTreeMap::new(),
            pending_locks: BTreeMap::new(),
            pending_exits: BTreeMap::new(),
            next_request_id: 1,
            status: String::new(),
            copied_lines: None,
            footer_notice: None,
            invite,
            share_notice: None,
            agent_sampler: AgentSamplingWorker::spawn(),
            agent_rosters: BTreeMap::new(),
            agent_roster_generation: 0,
            last_local_agent_entries: Vec::new(),
            loose_agents: Vec::new(),
            session_records: HashMap::new(),
            session_records_loaded: false,
            session_records_read_at: None,
            announced_fleet_membership: false,
            considered_fleet_invites: HashMap::new(),
            next_agent_roster_heartbeat: Instant::now(),
            last_agent_overlay_animation: Instant::now(),
            presence_generation: 0,
            last_local_presence: None,
            // A node exists before any terminal does, including on a machine
            // where none ever will.
            client_attached: false,
            seen_presence_epoch: 0,
            seen_agent_generations: BTreeMap::new(),
            presence: Vec::new(),
            coordinator_lost_at: None,
            had_peers: false,
            coordinator_left: None,
            ended: None,
            grace: crate::failover::configured_grace(),
            accept_task: None,
            rejoin_tx,
            rejoin_rx,
            rejoin_in_flight: false,
            rejoin_deadline: None,
            rejoin_cursor: 0,
            published_code: None,
            code_tx,
            code_rx,
            pending_role_persist: None,
            pending_session_name: None,
        };
        value.refresh_local_views();
        Ok(value)
    }

    pub fn set_session_id(&mut self, session_id: Vec<u8>) {
        self.session_id = session_id;
    }

    /// Hand over the endpoint's accept loop, which a promotion has to be able to replace.
    ///
    /// Owned here rather than by the caller that spawned it because the runtime is where the
    /// role changes: a member serving only pane subscriptions becomes a coordinator that must
    /// also answer joins, and the two loops cannot both be reading the same endpoint.
    pub fn set_accept_task(
        &mut self,
        task: tokio::task::JoinHandle<Result<(), crate::session::SessionError>>,
    ) {
        if let Some(previous) = self.accept_task.replace(task) {
            previous.abort();
        }
    }

    /// Shorten the wait before a missing coordinator is replaced. For tests.
    pub fn set_failover_grace(&mut self, grace: Duration) {
        self.grace = grace;
    }

    /// Whether this node currently serializes the session.
    ///
    /// Read rather than remembered: after a takeover or a step-down the role on the record
    /// this node started with is stale, and the attached client draws it every frame.
    pub fn is_coordinating(&self) -> bool {
        matches!(self.control, SharedControl::Host(_))
    }

    /// A role change the durable session record still has to be told about, once.
    pub fn take_role_persist(&mut self) -> Option<RolePersist> {
        self.pending_role_persist.take()
    }

    /// The coordinating session announced a new name. Applied by the node,
    /// which is what writes the finder record and the snapshot clients draw.
    pub fn rename_session(&mut self, name: &str) {
        if let SharedControl::Host(host) = &mut self.control {
            host.rename_session(name);
        }
    }

    pub fn take_pending_session_name(&mut self) -> Option<String> {
        self.pending_session_name.take()
    }

    pub fn local_focus(&self) -> (u64, u64) {
        (self.tui.current_tab(), self.tui.focused_pane())
    }

    pub fn local_peer_id(&self) -> Vec<u8> {
        self.control.peer_id()
    }

    pub(crate) fn share_ticket(&self) -> Option<&str> {
        self.invite.ticket.as_deref()
    }

    pub(crate) fn share_code(&self) -> Option<&str> {
        self.invite.code.as_deref()
    }

    pub(crate) fn share_code_pending(&self) -> bool {
        self.invite.code_pending
    }

    /// Current operator-facing status, empty when there is nothing to report.
    ///
    /// When the runtime drives its own terminal this is drawn directly, but under the
    /// node+client split the runtime is headless, so the node has to forward this to the
    /// attached client or the user never learns about a lost coordinator or a retrying
    /// pane.
    pub(crate) fn status(&self) -> &str {
        &self.status
    }

    /// Which network path each connected peer is actually using, and how far away it is.
    ///
    /// Travels the same headless route as `status`: the runtime holds the transport, so
    /// only it can see this, and only the client can draw it.
    ///
    /// Issue #165: a detached member's node keeps its connection open, so the
    /// link outlives the person. Counting it said `×3` with one guest left.
    /// It still counts when this session leans on it: that peer hosts a pane,
    /// or coordinates.
    pub(crate) fn peer_paths(&self) -> Vec<crate::transport::PeerPath> {
        self.transport
            .paths()
            .into_iter()
            .filter(|path| self.link_is_in_use(&path.peer_id))
            .collect()
    }

    fn link_is_in_use(&self, peer: &[u8]) -> bool {
        let layout = self.tui.snapshot();
        let coordinates = match &self.control {
            SharedControl::Host(_) => false,
            SharedControl::Member(member) => member.coordinator_peer_id == peer,
        };
        layout.members.iter().any(|member| member.peer_id == peer)
            && (coordinates
                || layout.panes.values().any(|pane| pane.host_peer_id == peer)
                || self
                    .presence
                    .iter()
                    .find(|entry| entry.peer_id == peer)
                    .is_none_or(|entry| entry.attached))
    }

    /// Whether this session is currently refusing new peers.
    ///
    /// Only the coordinator holds the answer, so a guest reports `false`: its own client
    /// learns the real state from the layout it is shown, not from here.
    pub(crate) fn session_locked(&self) -> bool {
        match &self.control {
            SharedControl::Host(host) => host.is_session_locked().unwrap_or(false),
            SharedControl::Member(_) => self.tui.session_locked(),
        }
    }

    pub(in crate::tui) fn exited_footer_notice(&self) -> Option<&'static str> {
        let pane = self.tui.snapshot().panes.get(&self.tui.focused_pane())?;
        if !pane.exited {
            return None;
        }
        if pane.host_peer_id == self.control.peer_id() {
            Some("exited — close with Ctrl+P, x")
        } else {
            Some("exited — input disabled; pane host can close with Ctrl+P, x")
        }
    }

    pub(in crate::tui) fn input_allowed(&self, pane_id: PaneId) -> bool {
        let peer_id = self.control.peer_id();
        self.tui
            .snapshot()
            .panes
            .get(&pane_id)
            .is_none_or(|pane| !pane.exited && (!pane.locked || pane.host_peer_id == peer_id))
    }

    /// Why this session is over, when somebody else ended it.
    pub(crate) fn ended(&self) -> Option<&str> {
        self.ended.as_deref()
    }

    pub(in crate::tui) fn shutdown(mut self) {
        // First, while the links are up: a member that hears nothing waits out
        // the grace window for a machine that is not coming back.
        if let SharedControl::Host(host) = &self.control {
            host.announce_departure();
        }
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        if let Some(published) = self.published_code.take() {
            self.runtime.block_on(published.retire());
        }
        self.agent_sampler.shutdown();
        for (_, mut pane) in std::mem::take(&mut self.local) {
            let _ = self.panes.remove_local_pane(pane.pane_id);
            let _ = pane.shutdown();
        }
        for (_, pane) in std::mem::take(&mut self.remote) {
            self.runtime.block_on(pane.pane.shutdown());
        }
        self.runtime.block_on(self.control.shutdown());
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        net::Ipv4Addr,
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use iroh::{Endpoint, RelayMode, endpoint::presets};
    use ratatui::layout::Rect;
    use tokio::sync::{mpsc, watch};

    use crate::{
        agent_detect::cwd_for_pid,
        layout::{Axis, NewPanePosition},
        lease::{LeaseManager, LeaseState},
        protocol::PaneDescriptor,
        screen::HostScreen,
        session::{
            HostPaneChannels, HostSession, LayoutControlEvent, SharedLayoutHost,
            layout_snapshot_from_state, pane_wire_id,
        },
        transport::{ALPN, Transport},
        tui::{UiIntent, pane::local::SharedLocalPane},
    };

    use super::{PublishedInvite, RolePersist, SharedLayoutRuntime};

    async fn loopback_transport() -> Transport {
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .expect("localhost address")
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .expect("loopback endpoint");
        Transport::from_endpoint(endpoint)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_ticket_only_publication_refreshes_the_host_invite() {
        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            2,
            8,
        )
        .expect("shared host");
        let ticket = host.ticket().clone();
        let ticket_text = ticket.to_string();
        let pane_server = host.pane_server();
        let host_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let initial = SharedLocalPane::spawn(1, 2, 8, host_id.clone()).expect("initial pty");
        pane_server
            .register_local_pane(
                PaneDescriptor {
                    pane_id: 1,
                    host_peer_id: host_id,
                    grid_rows: 2,
                    grid_cols: 8,
                    title: None,
                    locked: false,
                    exited: false,
                },
                initial.channels(),
            )
            .expect("initial pane registered");
        let state = host
            .session_snapshot()
            .expect("snapshot")
            .state
            .expect("layout state");
        let snapshot = layout_snapshot_from_state(&state).expect("render layout");
        let mut runtime = SharedLayoutRuntime::host(
            host,
            pane_server,
            snapshot,
            initial,
            ticket_text.clone(),
            Some(String::from("STALE")),
            tokio::runtime::Handle::current(),
        )
        .expect("runtime");

        if runtime
            .code_tx
            .send(PublishedInvite {
                ticket: ticket.clone(),
                published: None,
            })
            .is_err()
        {
            panic!("ticket-only publication queued");
        }
        runtime.invite.code_pending = true;
        assert!(runtime.drain_published_codes());
        assert!(
            !runtime.invite.code_pending,
            "a publish that failed is over, not still on its way"
        );

        let crate::tui::pane::control::SharedControl::Host(host) = &runtime.control else {
            panic!("the runtime is still hosting");
        };
        assert_eq!(
            host.ticket(),
            &ticket,
            "the live host has the refreshed ticket"
        );
        assert_eq!(runtime.invite.ticket.as_deref(), Some(ticket_text.as_str()));
        assert_eq!(runtime.invite.code, None, "a stale code is cleared");
        assert_eq!(
            runtime.pending_role_persist,
            Some(RolePersist {
                coordinating: true,
                ticket: Some(ticket_text),
                join_code: None,
            })
        );
    }

    /// One bot on one machine is one row, however many p2pmux that machine has
    /// in this session.
    ///
    /// An agent outside p2pmux is found by scanning the machine, and every node
    /// on that machine scans the same machine. A laptop with a session open and
    /// a second window that rejoined it -- the ordinary way to end up with two
    /// -- therefore reported every bot on it twice, under two member names,
    /// only one of which the machines rail had a row for. The list said four
    /// agents and the rail beside it said two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_nodes_on_one_machine_do_not_list_its_bots_twice() {
        use crate::protocol::{AgentRoster, AgentRosterEntry};

        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            2,
            8,
        )
        .expect("shared host");
        let pane_server = host.pane_server();
        let host_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let initial = SharedLocalPane::spawn(1, 2, 8, host_id.clone()).expect("initial pty");
        pane_server
            .register_local_pane(
                PaneDescriptor {
                    pane_id: 1,
                    host_peer_id: host_id.clone(),
                    grid_rows: 2,
                    grid_cols: 8,
                    title: None,
                    locked: false,
                    exited: false,
                },
                initial.channels(),
            )
            .expect("initial pane registered");
        let state = host
            .session_snapshot()
            .expect("snapshot")
            .state
            .expect("layout state");
        let snapshot = layout_snapshot_from_state(&state).expect("render layout");
        let mut runtime = SharedLayoutRuntime::host(
            host,
            pane_server,
            snapshot,
            initial,
            String::from("TESTCODE"),
            None,
            tokio::runtime::Handle::current(),
        )
        .expect("runtime");

        // Two members, two peer ids, one machine — the shape a second window
        // rejoining produces.
        let second_id = b"second-node-on-this-machine".to_vec();
        let mut snapshot = runtime.tui.snapshot().clone();
        snapshot.revision += 1;
        let endpoint_addr = snapshot.members[0].endpoint_addr.clone();
        for member in snapshot.members.iter_mut() {
            member.display_name = String::from("laptop");
            member.machine_id = b"one-machine".to_vec();
            member.kind = crate::layout::MemberKind::Machine;
        }
        snapshot.members.push(crate::layout::Member {
            peer_id: second_id.clone(),
            endpoint_addr,
            display_name: String::from("laptop"),
            kind: crate::layout::MemberKind::Machine,
            machine_proof: Default::default(),
            machine_id: b"one-machine".to_vec(),
        });
        runtime
            .tui
            .apply_snapshot(snapshot)
            .expect("two members on one machine");

        // Both of them scan the same box and find the same bot.
        let bot = |pid| AgentRosterEntry {
            pane_id: 0,
            process_pid: pid,
            agent_kind: String::from("hermes"),
            state: 0,
            cwd: String::from("/home/pelazas"),
            working_since_unix_ms: 0,
            session_name: String::new(),
            in_another_session: false,
        };
        for (generation, peer) in [&host_id, &second_id].into_iter().enumerate() {
            runtime.agent_rosters.insert(
                peer.clone(),
                AgentRoster {
                    host_peer_id: peer.clone(),
                    generation: generation as u64 + 1,
                    entries: vec![bot(4242)],
                },
            );
        }

        let rows = runtime.agent_overlay_rows();
        assert_eq!(
            rows.len(),
            1,
            "one process on one machine is one row: {rows:#?}"
        );
        assert_eq!(rows[0].process_pid, 4242);
        assert_eq!(
            rows[0].host, "laptop",
            "and it is attributed to the machine the rail draws, not to whichever \
             node happened to report it: {rows:#?}"
        );
        assert!(
            !rows[0].in_another_session(),
            "a bot in no session at all is still in no session: {rows:#?}"
        );

        // Issue #121. The same bot, reported by a machine that found a p2pmux
        // node above it and had no name to give: two sessions on one box under
        // two `HOME`s see each other's processes and not each other's records.
        // Without a name this row used to read `running outside p2pmux`, which
        // is the one thing it certainly was not.
        let mut nameless = bot(4243);
        nameless.in_another_session = true;
        // And the shape an older peer sends: a name, and no flag to go with it.
        let mut older_peer = bot(4244);
        older_peer.session_name = String::from("dakar");
        for (generation, peer) in [&host_id, &second_id].into_iter().enumerate() {
            runtime.agent_rosters.insert(
                peer.clone(),
                AgentRoster {
                    host_peer_id: peer.clone(),
                    generation: generation as u64 + 3,
                    entries: vec![bot(4242), nameless.clone(), older_peer.clone()],
                },
            );
        }

        let rows = runtime.agent_overlay_rows();
        let row_for = |pid: u32| {
            rows.iter()
                .find(|row| row.process_pid == pid)
                .unwrap_or_else(|| panic!("no row for {pid}: {rows:#?}"))
        };
        assert!(
            row_for(4243).in_another_session(),
            "a session with no name here is still a session: {rows:#?}"
        );
        assert_eq!(
            row_for(4243).pane_label,
            "another session",
            "and the column that says where it is says so too"
        );
        assert!(
            row_for(4244).in_another_session(),
            "and a name still answers it on its own, for a peer too old to send the flag"
        );
        assert_eq!(row_for(4244).pane_label, "session dakar");
        assert!(!row_for(4242).in_another_session());
        assert_eq!(row_for(4242).pane_label, "not in p2pmux");
    }

    /// A coordinator with one shell of its own and nobody else in the session.
    async fn hosting_runtime() -> SharedLayoutRuntime {
        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            2,
            8,
        )
        .expect("shared host");
        let pane_server = host.pane_server();
        let host_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let initial = SharedLocalPane::spawn(1, 2, 8, host_id.clone()).expect("initial pty");
        pane_server
            .register_local_pane(
                PaneDescriptor {
                    pane_id: 1,
                    host_peer_id: host_id,
                    grid_rows: 2,
                    grid_cols: 8,
                    title: None,
                    locked: false,
                    exited: false,
                },
                initial.channels(),
            )
            .expect("initial pane registered");
        let state = host
            .session_snapshot()
            .expect("snapshot")
            .state
            .expect("layout state");
        let snapshot = layout_snapshot_from_state(&state).expect("render layout");
        SharedLayoutRuntime::host(
            host,
            pane_server,
            snapshot,
            initial,
            String::from("TESTCODE"),
            None,
            tokio::runtime::Handle::current(),
        )
        .expect("runtime")
    }

    /// Issue #164: keys typed into a pane somebody else holds vanished.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn input_refused_by_a_held_pane_says_who_has_it_until_it_is_free() {
        use crate::lease::LeaseManager;
        let mut runtime = hosting_runtime().await;
        let guest = vec![7; 32];
        runtime.local.get_mut(&1).expect("pane").lease =
            LeaseManager::new(guest, std::time::Instant::now());

        runtime
            .node_input(Some(1), b"\x1b[<35;1;1M".to_vec())
            .expect("a mouse report");
        assert_eq!(runtime.status(), "", "moving the mouse is not typing");

        runtime
            .node_input(Some(1), b"echo hi\r".to_vec())
            .expect("input");
        assert!(
            runtime
                .status()
                .ends_with("your input was not sent; it frees up 30s after they stop"),
            "{}",
            runtime.status()
        );
        runtime.drain().expect("drain");
        assert!(!runtime.status().is_empty(), "still held, so still true");

        let _ = runtime
            .local
            .get_mut(&1)
            .expect("pane")
            .lease
            .clear_controller(std::time::Instant::now());
        assert!(runtime.drain().expect("drain"));
        assert_eq!(runtime.status(), "");

        runtime
            .node_input(Some(1), b"echo hi\r".to_vec())
            .expect("input");
        assert_eq!(runtime.status(), "", "a free pane takes it");
    }

    /// Issue #165: the badge went on counting guests who had detached.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_counts_while_somebody_or_some_pane_is_at_the_other_end() {
        let mut runtime = hosting_runtime().await;
        let guest = vec![7; 32];
        assert!(!runtime.link_is_in_use(&guest), "not a member");

        let mut shared = runtime.tui.snapshot().clone();
        shared.revision += 1;
        shared.members.push(crate::layout::Member {
            peer_id: guest.clone(),
            display_name: String::from("guest"),
            ..shared.members[0].clone()
        });
        runtime.tui.apply_snapshot(shared.clone()).expect("joined");
        assert!(runtime.link_is_in_use(&guest), "joined, not yet heard from");

        runtime.presence = vec![crate::protocol::Presence {
            peer_id: guest.clone(),
            generation: 1,
            tab_id: shared.tabs[0].tab_id,
            pane_id: 1,
            attached: false,
        }];
        assert!(!runtime.link_is_in_use(&guest), "detached");

        shared.revision += 1;
        shared.panes.get_mut(&1).expect("pane").host_peer_id = guest.clone();
        runtime.tui.apply_snapshot(shared).expect("their pane");
        assert!(runtime.link_is_in_use(&guest), "their pane is on screen");
    }

    /// Issue #225: a zoomed pane drew a bigger box around the same terminal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_zoomed_terminal_takes_the_screen_while_nobody_else_is_looking() {
        let mut runtime = hosting_runtime().await;
        let size = |runtime: &SharedLayoutRuntime| runtime.local[&1].screen.screen().size();
        let guest = vec![7; 32];

        // A guest hosts the other half of the tab and has not said where they
        // are looking.
        let mut shared = runtime.tui.snapshot().clone();
        shared.revision += 1;
        shared.members.push(crate::layout::Member {
            peer_id: guest.clone(),
            display_name: String::from("guest"),
            ..shared.members[0].clone()
        });
        let theirs = crate::layout::Pane {
            pane_id: 2,
            host_peer_id: guest.clone(),
            ..shared.panes[&1].clone()
        };
        shared.panes.insert(2, theirs);
        shared.tabs[0].root = crate::layout::Node::Split {
            axis: crate::layout::Axis::LeftRight,
            first_share_bps: 5_000,
            first: Box::new(crate::layout::Node::Leaf { pane_id: 1 }),
            second: Box::new(crate::layout::Node::Leaf { pane_id: 2 }),
        };
        let tab_id = shared.tabs[0].tab_id;
        runtime.tui.apply_snapshot(shared).expect("a shared split");
        runtime.node_resize(120, 40).expect("viewport");
        let split_size = size(&runtime);
        assert_eq!(split_size, (36, 58));

        runtime.node_zoom(Some(1)).expect("zoom");
        assert_eq!(size(&runtime), split_size, "their view must not clip");
        assert!(runtime.status().starts_with("zoom is a view only while"));

        let mut looking = crate::protocol::Presence {
            peer_id: guest,
            generation: 1,
            tab_id: tab_id + 1,
            pane_id: 99,
            attached: true,
        };
        runtime.presence = vec![looking.clone()];
        assert!(runtime.recheck_zoom().expect("they look elsewhere"));
        assert_eq!(size(&runtime), (36, 118));
        assert!(!runtime.status().contains("zoom"));
        assert!(!runtime.recheck_zoom().expect("recheck"), "decided once");

        looking.tab_id = tab_id;
        runtime.presence = vec![looking.clone()];
        assert!(runtime.recheck_zoom().expect("they look back"));
        assert_eq!(size(&runtime), split_size);

        looking.attached = false;
        runtime.presence = vec![looking];
        assert!(runtime.recheck_zoom().expect("they detach"));
        assert_eq!(size(&runtime), (36, 118));
        runtime.node_zoom(None).expect("unzoom");
        assert_eq!(size(&runtime), split_size);

        runtime.node_zoom(Some(2)).expect("zoom their pane");
        assert!(
            runtime.status().ends_with("sets the size of this pane"),
            "{}",
            runtime.status()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pushed_agent_status_is_confined_to_panes_this_node_hosts() {
        use crate::agent_detect::{AgentKind, AgentState};
        use crate::protocol::MAX_AGENT_CWD_BYTES;

        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            2,
            8,
        )
        .expect("shared host");
        let pane_server = host.pane_server();
        let host_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let initial = SharedLocalPane::spawn(1, 2, 8, host_id.clone()).expect("initial pty");
        pane_server
            .register_local_pane(
                PaneDescriptor {
                    pane_id: 1,
                    host_peer_id: host_id,
                    grid_rows: 2,
                    grid_cols: 8,
                    title: None,
                    locked: false,
                    exited: false,
                },
                initial.channels(),
            )
            .expect("initial pane registered");
        let state = host
            .session_snapshot()
            .expect("snapshot")
            .state
            .expect("layout state");
        let snapshot = layout_snapshot_from_state(&state).expect("render layout");
        let mut runtime = SharedLayoutRuntime::host(
            host,
            pane_server,
            snapshot,
            initial,
            String::from("TESTCODE"),
            None,
            tokio::runtime::Handle::current(),
        )
        .expect("runtime");

        assert!(
            runtime.apply_agent_status(1, "claude", "pending", "/repo", ""),
            "a producer may report for a pane this node hosts"
        );
        assert_eq!(
            runtime
                .local
                .get_mut(&1)
                .expect("local pane")
                .agent_tracker
                .listed_agent()
                .map(|listed| (listed.agent.kind, listed.state)),
            Some((AgentKind::Claude, AgentState::Pending))
        );

        // And the overlay actually gets a row for it. The tracker holding the
        // status is not the same thing as the overlay showing it: the roster
        // has to be published and read back before anything reaches the screen.
        runtime.publish_local_agent_roster();
        let rows = runtime.agent_overlay_rows();
        assert_eq!(rows.len(), 1, "the pushed status reached the roster");
        assert_eq!(rows[0].pane_id, 1);
        assert_eq!(rows[0].state, crate::protocol::AgentRosterState::Pending);

        // A pane id this node does not host is refused outright. This is the
        // local half of `Coordinator::accept_agent_roster`: without it, any
        // process on this machine could publish status for a peer's pane under
        // this node's authenticated peer id.
        assert!(
            !runtime.apply_agent_status(99, "claude", "pending", "/repo", ""),
            "a producer may not report for a pane hosted elsewhere"
        );

        // Unparseable kinds and statuses are refused rather than coerced.
        assert!(!runtime.apply_agent_status(1, "gemini", "pending", "/repo", ""));
        assert!(!runtime.apply_agent_status(1, "claude", "pendign", "/repo", ""));

        // An over-long cwd is cut at intake: letting it through would fail
        // `validate_agent_roster` and drop this host's entire roster.
        assert!(runtime.apply_agent_status(
            1,
            "claude",
            "working",
            &"/x".repeat(MAX_AGENT_CWD_BYTES),
            ""
        ));
        let cwd = runtime
            .local
            .get(&1)
            .and_then(|pane| pane.agent_tracker.pushed.as_ref())
            .map(|pushed| pushed.cwd.clone())
            .expect("pushed status");
        assert!(cwd.len() <= MAX_AGENT_CWD_BYTES);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_create_then_committed_delete_updates_its_local_pane_lifecycle() {
        let directory = std::env::temp_dir().join(format!(
            "p2pmux-runtime-create-cwd-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock is after epoch")
                .as_nanos()
        ));
        fs::create_dir(&directory).expect("create temporary directory");
        let expected_cwd = fs::canonicalize(&directory).expect("canonicalize temporary directory");
        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            2,
            8,
        )
        .expect("shared host");
        let pane_server = host.pane_server();
        let host_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let initial = SharedLocalPane::spawn(1, 2, 8, host_id.clone()).expect("initial pty");
        pane_server
            .register_local_pane(
                PaneDescriptor {
                    pane_id: 1,
                    host_peer_id: host_id,
                    grid_rows: 2,
                    grid_cols: 8,
                    title: None,
                    locked: false,
                    exited: false,
                },
                initial.channels(),
            )
            .expect("initial pane registered");
        let state = host
            .session_snapshot()
            .expect("snapshot")
            .state
            .expect("layout state");
        let snapshot = layout_snapshot_from_state(&state).expect("render layout");
        let mut runtime = SharedLayoutRuntime::host(
            host,
            pane_server,
            snapshot,
            initial,
            String::from("TESTCODE"),
            None,
            tokio::runtime::Handle::current(),
        )
        .expect("runtime");
        runtime.set_session_id(b"session".to_vec());

        let source_pid = runtime
            .local
            .get(&1)
            .and_then(|pane| pane.host.process_id())
            .expect("source PTY child PID");
        // A shell throws away what was typed before its line editor was up, and
        // how long that takes is between the machine and somebody's rc file, so
        // keep typing until the `cd` lands.
        let source_cwd = (0..60).find_map(|_| {
            runtime
                .local
                .get_mut(&1)
                .expect("source local pane")
                .host
                .write_input(format!("cd -- {}\n", directory.display()).as_bytes())
                .expect("change source PTY directory");
            (0..20).find_map(|_| {
                thread::sleep(Duration::from_millis(25));
                cwd_for_pid(source_pid)
                    .filter(|cwd| fs::canonicalize(cwd).ok().as_ref() == Some(&expected_cwd))
            })
        });
        assert!(source_cwd.is_some(), "source PTY changed directory");

        runtime
            .handle_intent(UiIntent::CreatePane {
                target_pane_id: 1,
                axis: Axis::LeftRight,
                position: NewPanePosition::Second,
                grid_rows: 2,
                grid_cols: 8,
            })
            .expect("create intent commits after registering a local pane");
        assert!(runtime.local.contains_key(&2));
        let created_pid = runtime
            .local
            .get(&2)
            .and_then(|pane| pane.host.process_id())
            .expect("created PTY child PID");
        assert_eq!(
            cwd_for_pid(created_pid)
                .as_ref()
                .and_then(|cwd| fs::canonicalize(cwd).ok()),
            Some(expected_cwd.clone())
        );
        assert!(runtime.panes.has_registered_pane(2).expect("pane registry"));
        assert!(
            runtime.provisional.is_empty(),
            "committed panes clear provisional state"
        );
        assert_eq!(runtime.tui.snapshot().panes.len(), 2);
        assert_eq!(runtime.tui.focused_pane(), 2);

        let area = Rect::new(0, 0, 120, 40);
        runtime.reflow_local_panes(area).expect("reflow the split");
        let focused = runtime.tui.focused_pane();
        let split_size = runtime
            .local
            .get(&focused)
            .expect("focused pane")
            .screen
            .screen()
            .size();
        assert!(runtime.tui.toggle_zoom(), "a split can be zoomed");
        runtime
            .reflow_local_panes(area)
            .expect("reflow while zoomed");
        assert_eq!(
            runtime
                .local
                .get(&focused)
                .expect("focused pane")
                .screen
                .screen()
                .size(),
            split_size,
            "zoom keeps the grid the session gave the pane"
        );
        runtime.tui.clear_zoom();

        let host_tab = runtime.tui.current_tab();
        let panes_before: Vec<u64> = runtime.local.keys().copied().collect();
        runtime
            .handle_intent(UiIntent::CreateTab {
                grid_rows: 2,
                grid_cols: 8,
            })
            .expect("new tab");
        let tab_pane = runtime
            .local
            .keys()
            .copied()
            .find(|pane_id| !panes_before.contains(pane_id))
            .expect("tab pane");
        assert_eq!(
            cwd_for_pid(
                runtime
                    .local
                    .get(&tab_pane)
                    .and_then(|pane| pane.host.process_id())
                    .expect("tab PTY")
            )
            .as_ref()
            .and_then(|cwd| fs::canonicalize(cwd).ok()),
            Some(expected_cwd.clone()),
            "a new tab inherits the focused pane's cwd"
        );
        let tab_id = runtime
            .tui
            .snapshot()
            .tabs
            .iter()
            .find(|tab| crate::tui::geometry::contains_leaf(&tab.root, tab_pane))
            .map(|tab| tab.tab_id)
            .expect("tab");
        runtime
            .handle_intent(UiIntent::DeleteTab { tab_id })
            .expect("delete tab");

        runtime.tui.select_pane(host_tab, 2, "test");
        let machine =
            crate::tui::member_label(&runtime.control.peer_id(), &runtime.tui.snapshot().members);
        let panes_before: Vec<u64> = runtime.local.keys().copied().collect();
        match runtime
            .ctl_try_spawn(&machine, vec![String::from("bash")], true)
            .expect("ctl spawn")
        {
            crate::ctl::CtlSpawn::Started(_) => {}
            crate::ctl::CtlSpawn::Reused(_) | crate::ctl::CtlSpawn::Busy => {
                panic!("ctl spawn should start a pane");
            }
        }
        let spawned_pane = runtime
            .local
            .keys()
            .copied()
            .find(|pane_id| !panes_before.contains(pane_id))
            .expect("ctl pane");
        assert_eq!(
            cwd_for_pid(
                runtime
                    .local
                    .get(&spawned_pane)
                    .and_then(|pane| pane.host.process_id())
                    .expect("ctl PTY")
            )
            .as_ref()
            .and_then(|cwd| fs::canonicalize(cwd).ok()),
            Some(expected_cwd.clone()),
            "ctl spawn inherits the focused pane's cwd"
        );
        let spawned_tab = runtime
            .tui
            .snapshot()
            .tabs
            .iter()
            .find(|tab| crate::tui::geometry::contains_leaf(&tab.root, spawned_pane))
            .map(|tab| tab.tab_id)
            .expect("ctl tab");
        runtime
            .handle_intent(UiIntent::DeleteTab {
                tab_id: spawned_tab,
            })
            .expect("delete ctl tab");
        runtime.tui.select_pane(host_tab, 2, "test");

        runtime.footer_notice = Some(String::from("layout request 5 rejected"));
        let peer_id = runtime.control.peer_id();
        let pane = runtime.local.get_mut(&2).expect("created local pane");
        pane.lease = LeaseManager::new(peer_id, Instant::now());
        let mut lease_rx = pane.lease_tx.subscribe();
        assert!(
            !runtime
                .handle_key(
                    KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
                    Rect::new(0, 0, 80, 24),
                )
                .expect("focus change")
        );
        assert_eq!(runtime.footer_notice, None);
        assert!(lease_rx.has_changed().expect("lease published immediately"));
        assert!(lease_rx.borrow_and_update().controller_peer_id.is_empty());

        runtime
            .handle_intent(UiIntent::DeletePane { pane_id: 2 })
            .expect("host-owned deletion commits");
        assert!(!runtime.local.contains_key(&2));
        assert!(
            !runtime.panes.has_registered_pane(2).expect("pane registry"),
            "committed removal revokes the direct-pane service before the PTY is shut down"
        );
        assert_eq!(runtime.tui.snapshot().panes.len(), 1);
        drop(runtime);
        fs::remove_dir(&directory).expect("remove temporary directory");
    }

    /// Issue #178: a guest waited five minutes to take over a session that had been ended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_coordinator_that_ends_its_session_says_so_to_its_members() {
        for lost in [false, true] {
            let host = SharedLayoutHost::with_display_name(
                HostSession::from_transport(loopback_transport().await).expect("host session"),
                String::from("box"),
                1,
                1,
            )
            .expect("shared host");
            let dispatcher = host
                .incoming_dispatcher(host.pane_server())
                .expect("single dispatcher");
            let dispatcher = tokio::spawn(async move { dispatcher.accept_loop().await });
            let mut member =
                crate::session::join_layout(loopback_transport().await, host.ticket().clone())
                    .await
                    .expect("member joins");
            let LayoutControlEvent::Snapshot(snapshot) =
                member.events.recv().await.expect("snapshot")
            else {
                panic!("member must receive snapshot first");
            };
            let session_id = host.ticket().session_id().to_vec();
            let panes = member.pane_server(session_id.clone()).expect("pane server");
            let mut runtime = SharedLayoutRuntime::member_from_state(
                member,
                panes,
                session_id,
                snapshot.state.expect("state"),
                tokio::runtime::Handle::current(),
            )
            .expect("member runtime");

            if lost {
                host.disconnect_peers();
            } else {
                host.announce_departure();
            }
            for _ in 0..200 {
                runtime.drain().expect("drain");
                if runtime.coordinator_lost_at.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(runtime.coordinator_lost_at.is_some());
            if lost {
                assert_eq!(runtime.ended(), None, "one that went quiet may be back");
                assert!(runtime.status().starts_with("coordinator unreachable"));
            } else {
                assert_eq!(runtime.ended(), Some("box ended the session"));
            }
            dispatcher.abort();
        }
    }

    /// Issue #179: a survivor took the session over and then refused every split, because it
    /// took the machine it had replaced for a room it had lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lone_survivor_that_takes_over_can_edit_the_layout() {
        let host = SharedLayoutHost::with_display_name(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            String::from("box"),
            1,
            1,
        )
        .expect("shared host");
        let dispatcher = host
            .incoming_dispatcher(host.pane_server())
            .expect("single dispatcher");
        let dispatcher = tokio::spawn(async move { dispatcher.accept_loop().await });
        let mut member =
            crate::session::join_layout(loopback_transport().await, host.ticket().clone())
                .await
                .expect("member joins");
        let LayoutControlEvent::Snapshot(snapshot) = member.events.recv().await.expect("snapshot")
        else {
            panic!("member must receive snapshot first");
        };
        let session_id = host.ticket().session_id().to_vec();
        let panes = member.pane_server(session_id.clone()).expect("pane server");
        let mut runtime = SharedLayoutRuntime::member_from_state(
            member,
            panes,
            session_id,
            snapshot.state.expect("state"),
            tokio::runtime::Handle::current(),
        )
        .expect("member runtime");
        runtime.grace = Duration::from_millis(300);

        // Gone without a word. The dial the survivor opens in the meantime fails late.
        dispatcher.abort();
        host.close().await;
        for _ in 0..200 {
            runtime.drain().expect("drain");
            if matches!(runtime.control, super::SharedControl::Host(_)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            matches!(runtime.control, super::SharedControl::Host(_)),
            "the survivor took over"
        );
        runtime
            .rejoin_tx
            .send(super::failover::Rejoin {
                peer_id: Vec::new(),
                result: Err(String::from("timed out")),
            })
            .expect("the late failure is delivered");
        for _ in 0..10 {
            runtime.drain().expect("drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!runtime.structural_edits_frozen());
        assert!(
            !runtime.status().contains("unreachable"),
            "{}",
            runtime.status()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn member_runtime_reconciles_snapshot_into_a_direct_remote_pane_attachment() {
        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            1,
            1,
        )
        .expect("shared host");
        let host_panes = host.pane_server();
        let host_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let screen = HostScreen::new(1, 1).expect("screen");
        let (_screen_tx, screen_rx) = watch::channel(screen.current_frame().clone());
        let (_lease_tx, lease_rx) = watch::channel(LeaseState {
            controller_peer_id: host_id.clone(),
            epoch: 1,
            last_activity: Instant::now(),
        });
        let (control_tx, _control_rx) = mpsc::channel(8);
        let descriptor = PaneDescriptor {
            pane_id: 1,
            host_peer_id: host_id.clone(),
            grid_rows: 1,
            grid_cols: 1,
            title: None,
            locked: false,
            exited: false,
        };
        host_panes
            .register_local_pane(
                descriptor.clone(),
                HostPaneChannels {
                    pane_id: pane_wire_id(1),
                    host_peer_id: host_id,
                    screen_rx: screen_rx.clone(),
                    lease_rx: lease_rx.clone(),
                    control_tx: control_tx.clone(),
                },
            )
            .expect("host pane");
        let dispatcher = host
            .incoming_dispatcher(host_panes.clone())
            .expect("single dispatcher");
        let dispatcher_task = tokio::spawn(async move { dispatcher.accept_loop().await });

        let mut member =
            crate::session::join_layout(loopback_transport().await, host.ticket().clone())
                .await
                .expect("member joins");
        let LayoutControlEvent::Snapshot(snapshot) = member.events.recv().await.expect("snapshot")
        else {
            panic!("member must receive snapshot first");
        };
        let state = snapshot.state.expect("state");
        let member_panes = member
            .pane_server(host.ticket().session_id().to_vec())
            .expect("member pane server");
        let mut runtime = SharedLayoutRuntime::member_from_state(
            member,
            member_panes,
            host.ticket().session_id().to_vec(),
            state.clone(),
            tokio::runtime::Handle::current(),
        )
        .expect("member runtime");
        for _ in 0..20 {
            runtime.drain().expect("runtime drain");
            if runtime.remote.contains_key(&1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            runtime.remote.contains_key(&1),
            "remote pane attached from snapshot"
        );

        host_panes
            .remove_local_pane(1)
            .expect("remove direct pane")
            .expect("registered pane");
        for _ in 0..20 {
            runtime.drain().expect("runtime drain after direct close");
            if !runtime.remote.contains_key(&1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            !runtime.remote.contains_key(&1),
            "a direct stream close removes the stale remote pane"
        );
        host_panes
            .register_local_pane(
                descriptor,
                HostPaneChannels {
                    pane_id: pane_wire_id(1),
                    host_peer_id: host.ticket().endpoint_addr().id.as_bytes().to_vec(),
                    screen_rx,
                    lease_rx,
                    control_tx,
                },
            )
            .expect("restore direct pane");
        runtime
            .apply_layout_state(&state)
            .expect("authoritative snapshot nudges reconnect");
        for _ in 0..20 {
            runtime.drain().expect("runtime drain after restore");
            if runtime.remote.contains_key(&1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            runtime.remote.contains_key(&1),
            "remote pane reconnects after a transient direct close"
        );
        dispatcher_task.abort();
    }
}
