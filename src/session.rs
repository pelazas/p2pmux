//! Authenticated Join/Welcome session handshakes over Iroh bi-streams.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::{
    EndpointAddr, EndpointId,
    endpoint::{
        ConnectingError, Connection, ConnectionError, Incoming, SendStream, VarInt, WriteError,
    },
};
use prost::Message as _;
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::timeout,
};

use crate::{
    layout::{
        Axis, LayoutError, LayoutSnapshot, MAX_MEMBERS, Member, MemberIdentity,
        MemberKind as LayoutMemberKind, NewPanePosition as LayoutNewPanePosition, Node, Pane,
        SessionState, Tab,
    },
    lease::LeaseState,
    ledger::{IntentSigner, LedgerVerifier, LedgerWriter, verify_intent},
    protocol::{
        AgentRoster, ControlLease, CoordinatorChangeRecord, CreatePane, CreateTab, DeletePane,
        DeleteTab, Delta, Envelope, HistoryPage, HistoryRequest, Input, Join, LayoutCommit,
        LayoutNode, LayoutReject, LayoutRejectReason, LayoutRequest, LayoutSplit, LayoutState,
        LedgerEntryKind, MAX_INPUT_BYTES, MarkPaneExited, MemberDescriptor,
        MemberKind as WireMemberKind, MembershipEvent, MembershipRecord,
        NewPanePosition as ProtocolNewPanePosition, PROTOCOL_VERSION, PaneDescriptor, PaneFailed,
        PaneReady, PaneReservation, PaneSubscribe, Presence, PresenceRoster, ProtocolError,
        ReleaseControl, RenamePane, RenameTab, SessionSnapshot, SetPaneLock, SetSplitRatio,
        Snapshot, SplitAxis, TabDescriptor, TakeControl, UpdatePaneGrids, Welcome, envelope,
    },
    screen::{FrozenHistory, ScreenFrame},
    ticket::{JoinTicket, TicketError},
    transport::{CONNECT_TIMEOUT, HANDSHAKE_TIMEOUT, Transport, TransportError},
};

pub const DEFAULT_PANE_ID: &[u8] = b"default-pane";
pub const DEFAULT_RESERVATION_TIMEOUT: Duration = Duration::from_secs(30);

/// In-memory authority for the shared layout. Network code authenticates callers before handing
/// their protocol messages to this type.
pub struct LayoutCoordinator {
    state: SessionState,
    coordinator_peer_id: Vec<u8>,
    ledger: LedgerWriter,
    reservations: BTreeMap<u64, ReservationContext>,
    agent_rosters: BTreeMap<Vec<u8>, AgentRoster>,
    presence: BTreeMap<Vec<u8>, Presence>,
    presence_epoch: u64,
    /// What welcomes and presence rosters call this session. Empty until the
    /// host that owns this coordinator has a name, and updated when that name
    /// changes so a roster published under this lock cannot carry an older one.
    session_name: String,
    reservation_timeout: Duration,
    locked: bool,
    roster: MemberRoster,
    /// The proved machine behind each peer on the roster, for those that have one. A peer id
    /// lasts as long as its process, so this is what recognizes a member that restarted.
    machines: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Members whose link died without a goodbye, and when. They keep their place and their
    /// panes until `away_grace` runs out.
    away: BTreeMap<Vec<u8>, Instant>,
    away_grace: Duration,
}

/// What applying one request did to the layout, before the ledger seals it.
///
/// Handlers used to build their own commit, which meant every one of them had to be handed
/// the author and the request bytes to record. Reporting what happened instead leaves a
/// single place where a change becomes an entry, so no path can quietly commit without
/// writing one.
enum Applied {
    /// The layout changed and the change needs sealing.
    Changed,
    /// A pane was reserved. Nothing is committed until its creator reports it live.
    Reserved(PaneReservation),
}

/// Which endpoint public keys the coordinator will let into this session.
///
/// The ticket secret is what gets a stranger *considered*; this roster is what decides. The
/// two used to be the same thing, which made refusal impossible to express: a ticket that
/// had been forwarded once could not be un-forwarded, and the only lever -- the session
/// lock -- shut the door on everybody at once. Naming keys instead means a refusal can be
/// about one person, and it outlives both an unlock and a reshared ticket.
///
/// Entries are keyed by the raw endpoint public key, which QUIC has already authenticated
/// by the time anything here is consulted, so a peer cannot claim to be someone else's
/// entry.
#[derive(Clone, Debug, Default)]
pub struct MemberRoster {
    entries: BTreeMap<Vec<u8>, RosterStatus>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RosterStatus {
    /// Admitted at least once, and welcome back through a locked door.
    Admitted,
    /// Turned away by name, whatever the lock says.
    Revoked,
}

impl MemberRoster {
    /// Record a key as admitted. A revoked key stays revoked: the whole point of revoking
    /// is that the holder cannot undo it by knocking again.
    pub fn admit(&mut self, peer_id: Vec<u8>) -> bool {
        if self.is_revoked(&peer_id) {
            return false;
        }
        self.entries.insert(peer_id, RosterStatus::Admitted);
        true
    }

    /// Turn one key away for the rest of the session. Returns whether this changed anything.
    pub fn revoke(&mut self, peer_id: Vec<u8>) -> bool {
        self.entries.insert(peer_id, RosterStatus::Revoked) != Some(RosterStatus::Revoked)
    }

    pub fn status(&self, peer_id: &[u8]) -> Option<RosterStatus> {
        self.entries.get(peer_id).copied()
    }

    pub fn is_admitted(&self, peer_id: &[u8]) -> bool {
        self.status(peer_id) == Some(RosterStatus::Admitted)
    }

    pub fn is_revoked(&self, peer_id: &[u8]) -> bool {
        self.status(peer_id) == Some(RosterStatus::Revoked)
    }

    /// Every key this session has an opinion about, in deterministic key order.
    pub fn entries(&self) -> impl Iterator<Item = (&[u8], RosterStatus)> {
        self.entries
            .iter()
            .map(|(peer_id, status)| (peer_id.as_slice(), *status))
    }
}

#[derive(Clone, Debug)]
struct ReservationContext {
    request_id: u64,
    creator_peer_id: Vec<u8>,
    deadline: Instant,
}

#[derive(Debug)]
pub enum CoordinatorError {
    Layout(LayoutError),
    EndpointIdentityMismatch,
    InvalidEndpointAddress,
    EndpointSerialization(serde_json::Error),
    /// A takeover by a peer the layout being taken over does not list as a member.
    NotAMember,
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layout(error) => write!(formatter, "layout error: {error:?}"),
            Self::EndpointIdentityMismatch => {
                formatter.write_str("endpoint identity did not match peer")
            }
            Self::InvalidEndpointAddress => {
                formatter.write_str("endpoint address was empty or invalid")
            }
            Self::EndpointSerialization(error) => {
                write!(formatter, "endpoint address serialization failed: {error}")
            }
            Self::NotAMember => {
                formatter.write_str("cannot take over a session this peer is not a member of")
            }
        }
    }
}

impl Error for CoordinatorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::EndpointSerialization(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LayoutError> for CoordinatorError {
    fn from(error: LayoutError) -> Self {
        Self::Layout(error)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CoordinatorResponse {
    Reservation(PaneReservation),
    Commit(LayoutCommit),
    Reject(LayoutReject),
}

#[derive(Clone, Debug, PartialEq)]
pub struct TargetedLayoutReject {
    pub peer_id: Vec<u8>,
    pub reject: LayoutReject,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MembershipChange {
    pub commit: LayoutCommit,
    pub invalidated_reservation: Option<TargetedLayoutReject>,
}

impl LayoutCoordinator {
    pub fn new(
        coordinator_peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
        ledger: LedgerWriter,
        grid_rows: u16,
        grid_cols: u16,
    ) -> Result<Self, CoordinatorError> {
        Self::new_with_display_name(
            coordinator_peer_id,
            endpoint_addr,
            ledger,
            String::new(),
            grid_rows,
            grid_cols,
        )
    }

    pub fn new_with_display_name(
        coordinator_peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
        ledger: LedgerWriter,
        display_name: String,
        grid_rows: u16,
        grid_cols: u16,
    ) -> Result<Self, CoordinatorError> {
        Self::with_reservation_timeout_and_display_name(
            coordinator_peer_id,
            endpoint_addr,
            ledger,
            display_name,
            grid_rows,
            grid_cols,
            DEFAULT_RESERVATION_TIMEOUT,
            Instant::now(),
        )
    }

    pub fn with_reservation_timeout(
        coordinator_peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
        ledger: LedgerWriter,
        grid_rows: u16,
        grid_cols: u16,
        reservation_timeout: Duration,
        now: Instant,
    ) -> Result<Self, CoordinatorError> {
        Self::with_reservation_timeout_and_display_name(
            coordinator_peer_id,
            endpoint_addr,
            ledger,
            String::new(),
            grid_rows,
            grid_cols,
            reservation_timeout,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_reservation_timeout_and_display_name(
        coordinator_peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
        ledger: LedgerWriter,
        display_name: String,
        grid_rows: u16,
        grid_cols: u16,
        reservation_timeout: Duration,
        _now: Instant,
    ) -> Result<Self, CoordinatorError> {
        let endpoint_addr = serialized_endpoint(&coordinator_peer_id, endpoint_addr)?;
        Ok(Self {
            state: SessionState::new_with_identity(
                coordinator_peer_id.clone(),
                endpoint_addr,
                local_identity(display_name, &coordinator_peer_id),
                grid_rows,
                grid_cols,
            )?,
            coordinator_peer_id,
            ledger,
            reservations: BTreeMap::new(),
            agent_rosters: BTreeMap::new(),
            presence: BTreeMap::new(),
            presence_epoch: 0,
            session_name: String::new(),
            reservation_timeout,
            locked: false,
            roster: MemberRoster::default(),
            machines: BTreeMap::new(),
            away: BTreeMap::new(),
            away_grace: crate::failover::configured_grace(),
        })
    }

    /// Take authority over a session that already exists, from its last committed layout.
    ///
    /// The counterpart to the constructors above, which all begin a session. This one
    /// inherits one: the tabs, panes and join order every member is already looking at, and
    /// a ledger resumed at the head this member last verified rather than restarted.
    ///
    /// Everyone in that member list is pre-admitted. They were admitted by the coordinator
    /// that left, and a takeover is not the moment to make a room full of people knock
    /// again -- especially in a locked session, where the lock exists to keep strangers out
    /// rather than to expel the people already inside.
    ///
    /// The session lock itself is not inherited. It is the departed coordinator's live
    /// setting, not a fact about the layout, so it is not in the snapshot to read; a
    /// successor that guessed wrong would either leak a locked session open or wall a
    /// deliberately open one shut. Starting unlocked is the recoverable half of that, and
    /// the new coordinator can lock it again in one keystroke.
    pub fn restore(
        coordinator_peer_id: Vec<u8>,
        snapshot: LayoutSnapshot,
        ledger: LedgerWriter,
        reservation_timeout: Duration,
    ) -> Result<Self, CoordinatorError> {
        let state = SessionState::restore(snapshot)?;
        if !state
            .members()
            .iter()
            .any(|member| member.peer_id == coordinator_peer_id)
        {
            return Err(CoordinatorError::NotAMember);
        }
        let mut roster = MemberRoster::default();
        let mut machines = BTreeMap::new();
        for member in state.members() {
            roster.admit(member.peer_id.clone());
            if !member.machine_id.is_empty() {
                machines.insert(member.peer_id.clone(), member.machine_id.clone());
            }
        }
        Ok(Self {
            state,
            coordinator_peer_id,
            ledger,
            reservations: BTreeMap::new(),
            agent_rosters: BTreeMap::new(),
            presence: BTreeMap::new(),
            presence_epoch: 0,
            session_name: String::new(),
            reservation_timeout,
            locked: false,
            roster,
            machines,
            away: BTreeMap::new(),
            away_grace: crate::failover::configured_grace(),
        })
    }

    /// Whether the session has no room for another member.
    ///
    /// Checked before the coordinator welcomes a joiner: `add_member` enforces the same
    /// limit, but it only runs after `Welcome` has already been sent, which would tell a
    /// peer it is admitted and then drop it.
    pub fn is_full(&self) -> bool {
        self.state.members().len() >= MAX_MEMBERS
    }

    /// Whether this peer would take a new seat, or is simply coming back to the one it has.
    ///
    /// A full session must still let its own members reconnect. Otherwise the cap turns into
    /// a trap: eight people, one dropped stream, and the peer that owns half the panes can
    /// never get back in -- and after a takeover, where every survivor rejoins, nobody could.
    pub fn is_full_for(&self, peer_id: &[u8]) -> bool {
        self.is_full()
            && !self
                .state
                .members()
                .iter()
                .any(|member| member.peer_id == peer_id)
    }

    /// Whether the host has closed the session to newcomers.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Close or reopen the session to new peers. Returns whether the state changed.
    ///
    /// Locking deliberately does not evict anybody: the people already working keep
    /// working, and the lock only governs the door. Reconnecting after a transient drop
    /// therefore still succeeds, because such a peer is already on the admitted roster.
    pub fn set_locked(&mut self, locked: bool) -> bool {
        let changed = self.locked != locked;
        self.locked = locked;
        changed
    }

    /// Whether this peer has been admitted at some point in this session's life.
    ///
    /// Kept separately from the member list because a member who drops off the roster
    /// during a disconnect must still be able to come back through a locked door.
    pub fn is_admitted(&self, peer_id: &[u8]) -> bool {
        self.roster.is_admitted(peer_id)
    }

    /// Record a peer as admitted, so a later lock cannot shut it out of its own session.
    pub fn remember_admitted(&mut self, peer_id: Vec<u8>) {
        self.roster.admit(peer_id);
    }

    /// Record the machine an admitted peer runs on. `identity` is checked here, so a machine
    /// id the peer cannot prove is not remembered.
    pub fn remember_machine(&mut self, peer_id: &[u8], identity: MemberIdentity) {
        let machine_id = identity.verified_for(peer_id).machine_id;
        if !machine_id.is_empty() {
            self.machines.insert(peer_id.to_vec(), machine_id);
        }
    }

    /// Whether `peer_id` proves it runs on a machine this session already admitted.
    ///
    /// Issue #175: a member whose p2pmux restarted comes back under a new peer id, and a
    /// locked session refused it as a stranger. A machine any of whose peers was revoked is
    /// not let back this way, or restarting would undo the revocation.
    pub fn is_admitted_machine(&self, peer_id: &[u8], identity: MemberIdentity) -> bool {
        let machine_id = identity.verified_for(peer_id).machine_id;
        let mut peers = self
            .machines
            .iter()
            .filter(|(_, known)| !machine_id.is_empty() && **known == machine_id)
            .map(|(peer, _)| peer)
            .peekable();
        peers.peek().is_some() && peers.all(|peer| self.roster.is_admitted(peer))
    }

    /// Whether this peer has been turned away by name.
    pub fn is_revoked(&self, peer_id: &[u8]) -> bool {
        self.roster.is_revoked(peer_id)
    }

    /// Strike one key off the roster. Returns whether this changed anything.
    ///
    /// Only the roster is touched here. Evicting the member that key is currently using --
    /// dropping its control connection and committing its departure -- is the caller's job,
    /// because only the caller can reach the connection; see
    /// [`SharedLayoutHost::revoke_member`].
    pub fn revoke(&mut self, peer_id: Vec<u8>) -> bool {
        self.roster.revoke(peer_id)
    }

    /// The roster as the coordinator sees it, for callers that want to show or audit it.
    pub fn roster(&self) -> &MemberRoster {
        &self.roster
    }

    pub fn session_snapshot(&self) -> Result<SessionSnapshot, CoordinatorError> {
        Ok(SessionSnapshot {
            state: Some(self.protocol_layout_state()?),
        })
    }

    /// Return the cached full-replacement rosters in deterministic host order.
    pub fn agent_rosters(&self) -> Vec<AgentRoster> {
        self.agent_rosters.values().cloned().collect()
    }

    /// Accept a host's latest full roster after checking the authoritative layout.
    ///
    /// The authenticated connection identity always wins over the message's claimed host ID.
    pub fn accept_agent_roster(
        &mut self,
        authenticated_peer_id: &[u8],
        mut roster: AgentRoster,
    ) -> Option<AgentRoster> {
        if !self
            .state
            .members()
            .iter()
            .any(|member| member.peer_id == authenticated_peer_id)
        {
            return None;
        }
        // A peer may only report agents in panes it hosts. An agent that is in
        // no pane — a bot under systemd — is exempt from *that* check and not
        // from the one that matters: the roster is filed under the peer that
        // sent it, so a peer can still only ever say what is running on itself.
        if roster.entries.iter().any(|entry| {
            entry.pane_id != 0
                && self
                    .state
                    .pane(entry.pane_id)
                    .is_none_or(|pane| pane.host_peer_id != authenticated_peer_id)
        }) {
            return None;
        }
        if self
            .agent_rosters
            .get(authenticated_peer_id)
            .is_some_and(|current| roster.generation <= current.generation)
        {
            return None;
        }
        roster.host_peer_id = authenticated_peer_id.to_vec();
        self.agent_rosters
            .insert(authenticated_peer_id.to_vec(), roster.clone());
        Some(roster)
    }

    /// Return the cached presence of every member in deterministic peer order.
    pub fn presence(&self) -> Vec<Presence> {
        self.presence.values().cloned().collect()
    }

    /// Counts accepted presence updates. The coordinator does not receive its own
    /// broadcasts, so its renderer polls this to notice that somebody else moved.
    pub fn presence_epoch(&self) -> u64 {
        self.presence_epoch
    }

    pub fn session_name(&self) -> &str {
        &self.session_name
    }

    pub fn set_session_name(&mut self, name: &str) {
        self.session_name = name.to_owned();
    }

    /// Every member's presence plus the session name, read together.
    ///
    /// The name has to come from the same lock as the entries. A roster built
    /// from an earlier read can be published after a rename and put the old
    /// name back in the latest-wins presence slot.
    pub fn presence_roster(&self) -> PresenceRoster {
        PresenceRoster {
            entries: self.presence(),
            session_name: self.session_name.clone(),
        }
    }

    /// Accept a member's latest focus after checking it against the authoritative layout.
    ///
    /// Like the agent roster, the authenticated connection identity always wins over the
    /// message's claimed peer id, and a stale generation is dropped. Unlike the roster,
    /// the location is not required to exist: a member can focus a pane in the same breath
    /// another member deletes it, and rejecting that would strand them nowhere. An unknown
    /// tab or pane simply draws no marker until their next update.
    pub fn accept_presence(
        &mut self,
        authenticated_peer_id: &[u8],
        mut presence: Presence,
    ) -> Option<Presence> {
        if !self
            .state
            .members()
            .iter()
            .any(|member| member.peer_id == authenticated_peer_id)
        {
            return None;
        }
        if self
            .presence
            .get(authenticated_peer_id)
            .is_some_and(|current| presence.generation <= current.generation)
        {
            return None;
        }
        presence.peer_id = authenticated_peer_id.to_vec();
        if !presence.attached {
            // A detached member is looking at nothing. Normalize here so no renderer has
            // to remember that the location is meaningless when the flag is false.
            presence.tab_id = 0;
            presence.pane_id = 0;
        }
        self.presence
            .insert(authenticated_peer_id.to_vec(), presence.clone());
        self.presence_epoch = self.presence_epoch.saturating_add(1);
        Some(presence)
    }

    pub fn admit(
        &mut self,
        peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
    ) -> Result<MembershipChange, CoordinatorError> {
        self.admit_with_display_name(peer_id, endpoint_addr, String::new())
    }

    /// Admit a peer, or readmit one the layout already lists.
    ///
    /// Rejoining is ordinary, not exceptional. A member whose control stream dropped comes
    /// back through this door, and after a takeover every survivor does -- the successor
    /// inherited a member list with all of them already in it, and refusing them would leave
    /// a coordinator that no member could attach to.
    ///
    /// The readmission is an endpoint refresh rather than a fresh join, because that is what
    /// actually happened and because a rejoin is exactly when an address is likely to have
    /// changed: the usual reason a stream dropped is that the network underneath it moved.
    pub fn admit_with_display_name(
        &mut self,
        peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
        display_name: String,
    ) -> Result<MembershipChange, CoordinatorError> {
        self.admit_with_identity(
            peer_id,
            endpoint_addr,
            crate::layout::MemberIdentity {
                display_name,
                ..Default::default()
            },
        )
    }

    pub fn admit_with_identity(
        &mut self,
        peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
        identity: crate::layout::MemberIdentity,
    ) -> Result<MembershipChange, CoordinatorError> {
        let endpoint_addr = serialized_endpoint(&peer_id, endpoint_addr)?;
        self.away.remove(&peer_id);
        if let Some(existing) = self
            .state
            .members()
            .iter()
            .find(|member| member.peer_id == peer_id)
        {
            // Only touch the layout if the address actually moved. A member whose network is
            // flapping comes back through here every couple of seconds, and rewriting an
            // identical address would advance the revision every time -- a burst of layout
            // commits caused by nothing, at exactly the moment the session is least able to
            // absorb one.
            if existing.endpoint_addr == endpoint_addr {
                return self.membership_change(peer_id, MembershipEvent::Joined, None);
            }
            let invalidated = self.state.update_member_endpoint(
                self.state.revision(),
                &peer_id,
                endpoint_addr,
            )?;
            return self.membership_change(peer_id, MembershipEvent::EndpointChanged, invalidated);
        }
        let invalidated = self.state.add_member_with_identity(
            self.state.revision(),
            peer_id.clone(),
            endpoint_addr,
            identity,
        )?;
        // Here rather than at the top of this function, so a member whose
        // network flapped and came back through the readmission branch above is
        // not counted as somebody new arriving.
        crate::telemetry::bump(crate::telemetry::Counter::Peers, 1);
        // Two members is the whole product. One person in a p2pmux session is
        // using a worse tmux, and every number that does not distinguish the two
        // flatters the thing that has not been proved yet.
        if self.state.members().len() >= 2 {
            crate::telemetry::mark_activated();
        }
        self.membership_change(peer_id, MembershipEvent::Joined, invalidated)
    }

    /// Adopt what a member has just said it is.
    ///
    /// `Ok(None)` when nothing moved, which is the common answer: a member
    /// re-announcing something it has already said must not cost a revision.
    pub fn declare_member_kind(
        &mut self,
        authenticated_peer_id: &[u8],
        kind: crate::layout::MemberKind,
    ) -> Result<Option<MembershipChange>, CoordinatorError> {
        let Some(invalidated) =
            self.state
                .update_member_kind(self.state.revision(), authenticated_peer_id, kind)?
        else {
            return Ok(None);
        };
        self.membership_change(
            authenticated_peer_id.to_vec(),
            MembershipEvent::EndpointChanged,
            invalidated,
        )
        .map(Some)
    }

    fn reservation_in_flight(&self) -> bool {
        !self.reservations.is_empty()
    }

    pub fn update_member_endpoint(
        &mut self,
        authenticated_peer_id: &[u8],
        endpoint_addr: EndpointAddr,
    ) -> Result<MembershipChange, CoordinatorError> {
        let endpoint_addr = serialized_endpoint(authenticated_peer_id, endpoint_addr)?;
        let invalidated = self.state.update_member_endpoint(
            self.state.revision(),
            authenticated_peer_id,
            endpoint_addr,
        )?;
        self.membership_change(
            authenticated_peer_id.to_vec(),
            MembershipEvent::EndpointChanged,
            invalidated,
        )
    }

    fn has_member(&self, peer_id: &[u8]) -> bool {
        self.state
            .members()
            .iter()
            .any(|member| member.peer_id == peer_id)
    }

    /// Keep the place of a member that went quiet, because it may be back.
    ///
    /// Issue #152: thirty seconds without a network used to close the shells on the machine
    /// that lost it. Returns when it was marked, for the expiry to recognize its own mark by.
    fn mark_away(&mut self, peer_id: &[u8]) -> Option<Instant> {
        if !self.has_member(peer_id) {
            return None;
        }
        self.forget_presence(peer_id);
        let since = Instant::now();
        self.away.insert(peer_id.to_vec(), since);
        Some(since)
    }

    pub fn is_away(&self, peer_id: &[u8]) -> bool {
        self.away.contains_key(peer_id)
    }

    /// Who has been away longest, for a full session that has somebody new at the door.
    fn longest_away(&self) -> Option<Vec<u8>> {
        self.away
            .iter()
            .min_by_key(|(_, since)| **since)
            .map(|(peer_id, _)| peer_id.clone())
    }

    fn forget_presence(&mut self, peer_id: &[u8]) {
        if self.presence.remove(peer_id).is_some() {
            self.presence_epoch = self.presence_epoch.saturating_add(1);
        }
    }

    pub fn remove_member(&mut self, peer_id: &[u8]) -> Result<MembershipChange, CoordinatorError> {
        let invalidated = self.state.remove_member(peer_id)?;
        self.away.remove(peer_id);
        self.prune_agent_rosters();
        self.forget_presence(peer_id);
        self.membership_change(peer_id.to_vec(), MembershipEvent::Left, invalidated)
    }

    pub fn handle_request(
        &mut self,
        authenticated_peer_id: &[u8],
        request: LayoutRequest,
    ) -> CoordinatorResponse {
        self.handle_request_at(authenticated_peer_id, request, Instant::now())
    }

    pub fn handle_request_at(
        &mut self,
        authenticated_peer_id: &[u8],
        mut request: LayoutRequest,
        now: Instant,
    ) -> CoordinatorResponse {
        let request_id = request.request_id;
        let action_count = usize::from(request.create_pane.is_some())
            + usize::from(request.delete_pane.is_some())
            + usize::from(request.create_tab.is_some())
            + usize::from(request.delete_tab.is_some())
            + usize::from(request.set_split_ratio.is_some())
            + usize::from(request.update_pane_grids.is_some());
        let action_count = action_count
            + usize::from(request.rename_pane.is_some())
            + usize::from(request.rename_tab.is_some())
            + usize::from(request.set_pane_lock.is_some())
            + usize::from(request.mark_pane_exited.is_some());
        if request_id == 0 || request.base_revision == 0 || action_count != 1 {
            return reject(request_id, LayoutRejectReason::Malformed);
        }
        // Taken out before encoding, so the bytes hashed here are the bytes the author
        // hashed: a signature cannot cover itself. Then captured before the request is
        // pulled apart, because the ledger records what was asked for rather than a
        // reconstruction of it after the fact.
        let author_signature = std::mem::take(&mut request.author_signature);
        let payload = request.encode_to_vec();
        if !verify_intent(
            self.ledger.session_id(),
            authenticated_peer_id,
            LedgerEntryKind::LayoutChange,
            &payload,
            &author_signature,
        ) {
            return reject(request_id, LayoutRejectReason::Unsigned);
        }

        let result = if let Some(create) = request.create_pane {
            self.reserve_pane(
                authenticated_peer_id,
                request.base_revision,
                create,
                request_id,
                now,
            )
        } else if let Some(delete) = request.delete_pane {
            self.delete_pane(authenticated_peer_id, request.base_revision, delete)
        } else if let Some(create) = request.create_tab {
            self.reserve_tab(
                authenticated_peer_id,
                request.base_revision,
                create,
                request_id,
                now,
            )
        } else if let Some(delete) = request.delete_tab {
            self.delete_tab(authenticated_peer_id, request.base_revision, delete)
        } else if let Some(ratio) = request.set_split_ratio {
            self.set_split_ratio(authenticated_peer_id, request.base_revision, ratio)
        } else if let Some(grids) = request.update_pane_grids {
            self.update_pane_grids(authenticated_peer_id, request.base_revision, grids)
        } else if let Some(rename) = request.rename_pane {
            self.rename_pane(authenticated_peer_id, request.base_revision, rename)
        } else if let Some(rename) = request.rename_tab {
            self.rename_tab(authenticated_peer_id, request.base_revision, rename)
        } else if let Some(lock) = request.set_pane_lock {
            self.set_pane_lock(authenticated_peer_id, request.base_revision, lock)
        } else if let Some(exited) = request.mark_pane_exited {
            self.mark_pane_exited(authenticated_peer_id, request.base_revision, exited)
        } else {
            Err(LayoutError::InvalidSnapshot)
        };

        match result {
            Ok(Applied::Reserved(reservation)) => CoordinatorResponse::Reservation(reservation),
            Ok(Applied::Changed) => {
                self.prune_agent_rosters();
                match self.layout_commit(
                    authenticated_peer_id.to_vec(),
                    LedgerEntryKind::LayoutChange,
                    payload,
                    author_signature,
                ) {
                    Ok(commit) => CoordinatorResponse::Commit(commit),
                    Err(error) => reject(request_id, reject_reason(&layout_error(error))),
                }
            }
            Err(error) => reject(request_id, reject_reason(&error)),
        }
    }

    pub fn handle_pane_ready(
        &mut self,
        authenticated_peer_id: &[u8],
        mut ready: PaneReady,
    ) -> CoordinatorResponse {
        if ready.reservation_id == 0 || ready.base_revision == 0 || ready.request_id == 0 {
            return reject(ready.request_id, LayoutRejectReason::Malformed);
        }
        let author_signature = std::mem::take(&mut ready.author_signature);
        let payload = ready.encode_to_vec();
        if !verify_intent(
            self.ledger.session_id(),
            authenticated_peer_id,
            LedgerEntryKind::PaneReady,
            &payload,
            &author_signature,
        ) {
            return reject(ready.request_id, LayoutRejectReason::Unsigned);
        }
        let Some(context) = self.reservations.get(&ready.reservation_id) else {
            return reject(ready.request_id, LayoutRejectReason::ReservationFailure);
        };
        if context.request_id != ready.request_id {
            return reject(ready.request_id, LayoutRejectReason::ReservationFailure);
        }
        match self.state.pane_ready(
            authenticated_peer_id,
            ready.base_revision,
            ready.reservation_id,
        ) {
            Ok(_) => {
                self.reservations.remove(&ready.reservation_id);
                match self.layout_commit(
                    authenticated_peer_id.to_vec(),
                    LedgerEntryKind::PaneReady,
                    payload,
                    author_signature,
                ) {
                    Ok(commit) => CoordinatorResponse::Commit(commit),
                    Err(error) => reject(ready.request_id, reject_reason(&layout_error(error))),
                }
            }
            Err(error) => reject(ready.request_id, reject_reason(&error)),
        }
    }

    pub fn cancel_reservation(
        &mut self,
        authenticated_peer_id: &[u8],
        reservation_id: u64,
    ) -> Result<(), CoordinatorError> {
        self.state
            .cancel_reservation(authenticated_peer_id, reservation_id)?;
        self.reservations.remove(&reservation_id);
        Ok(())
    }

    pub fn expire_reservation(&mut self, reservation_id: u64) -> Result<(), CoordinatorError> {
        self.state.expire_reservation(reservation_id)?;
        self.reservations.remove(&reservation_id);
        Ok(())
    }

    pub fn expire_reservation_at(
        &mut self,
        now: Instant,
    ) -> Result<Option<TargetedLayoutReject>, CoordinatorError> {
        let Some((&reservation_id, context)) = self.reservations.iter().next() else {
            return Ok(None);
        };
        if now < context.deadline {
            return Ok(None);
        }
        let context = context.clone();
        self.state.expire_reservation(reservation_id)?;
        self.reservations.remove(&reservation_id);
        Ok(Some(targeted_reject(
            context.creator_peer_id,
            context.request_id,
            LayoutRejectReason::ReservationFailure,
        )))
    }

    pub fn expire_reservation_if_at(
        &mut self,
        reservation_id: u64,
        now: Instant,
    ) -> Result<Option<TargetedLayoutReject>, CoordinatorError> {
        if !self.reservations.contains_key(&reservation_id) {
            return Ok(None);
        }
        self.expire_reservation_at(now)
    }

    pub fn handle_pane_failed(
        &mut self,
        authenticated_peer_id: &[u8],
        failed: PaneFailed,
    ) -> TargetedLayoutReject {
        if failed.reservation_id == 0 || failed.request_id == 0 || failed.base_revision == 0 {
            return targeted_reject(
                authenticated_peer_id.to_vec(),
                failed.request_id,
                LayoutRejectReason::Malformed,
            );
        }
        let Some(context) = self.reservations.get(&failed.reservation_id) else {
            return targeted_reject(
                authenticated_peer_id.to_vec(),
                failed.request_id,
                LayoutRejectReason::ReservationFailure,
            );
        };
        if context.request_id != failed.request_id {
            return targeted_reject(
                authenticated_peer_id.to_vec(),
                failed.request_id,
                LayoutRejectReason::ReservationFailure,
            );
        }
        match self.state.fail_reservation(
            authenticated_peer_id,
            failed.base_revision,
            failed.reservation_id,
        ) {
            Ok(()) => match self.reservations.remove(&failed.reservation_id) {
                // The refusal is carried back to whoever asked, as a refusal.
                // A machine that said no and a pty that would not start are
                // different answers and the person waiting acts on them
                // differently.
                Some(context) => targeted_reject(
                    context.creator_peer_id,
                    context.request_id,
                    if failed.refused {
                        LayoutRejectReason::TargetRefused
                    } else {
                        LayoutRejectReason::ReservationFailure
                    },
                ),
                None => targeted_reject(
                    authenticated_peer_id.to_vec(),
                    failed.request_id,
                    LayoutRejectReason::ReservationFailure,
                ),
            },
            Err(error) => targeted_reject(
                authenticated_peer_id.to_vec(),
                failed.request_id,
                reject_reason(&error),
            ),
        }
    }

    fn reserve_pane(
        &mut self,
        authenticated_peer_id: &[u8],
        base_revision: u64,
        create: CreatePane,
        request_id: u64,
        now: Instant,
    ) -> Result<Applied, LayoutError> {
        let axis = protocol_axis(create.axis)?;
        let position = protocol_pane_position(create.position)?;
        let (grid_rows, grid_cols) = protocol_grid(create.grid_rows, create.grid_cols)?;
        if create.target_pane_id == 0 {
            return Err(LayoutError::InvalidSnapshot);
        }
        let reservation = self.state.reserve_pane_on(
            authenticated_peer_id,
            target_peer(authenticated_peer_id, &create.target_peer_id),
            base_revision,
            create.target_pane_id,
            axis,
            position,
            grid_rows,
            grid_cols,
        )?;
        self.reservations.insert(
            reservation.reservation_id,
            ReservationContext {
                request_id,
                creator_peer_id: authenticated_peer_id.to_vec(),
                deadline: now + self.reservation_timeout,
            },
        );
        Ok(Applied::Reserved(protocol_reservation(
            reservation,
            request_id,
            base_revision,
            create.command,
        )))
    }

    fn reserve_tab(
        &mut self,
        authenticated_peer_id: &[u8],
        base_revision: u64,
        create: CreateTab,
        request_id: u64,
        now: Instant,
    ) -> Result<Applied, LayoutError> {
        let (grid_rows, grid_cols) = protocol_grid(create.grid_rows, create.grid_cols)?;
        let reservation = self.state.reserve_tab_on(
            authenticated_peer_id,
            target_peer(authenticated_peer_id, &create.target_peer_id),
            base_revision,
            grid_rows,
            grid_cols,
        )?;
        self.reservations.insert(
            reservation.reservation_id,
            ReservationContext {
                request_id,
                creator_peer_id: authenticated_peer_id.to_vec(),
                deadline: now + self.reservation_timeout,
            },
        );
        Ok(Applied::Reserved(protocol_reservation(
            reservation,
            request_id,
            base_revision,
            create.command,
        )))
    }

    fn delete_pane(
        &mut self,
        authenticated_peer_id: &[u8],
        base_revision: u64,
        delete: DeletePane,
    ) -> Result<Applied, LayoutError> {
        if delete.pane_id == 0 {
            return Err(LayoutError::InvalidSnapshot);
        }
        self.state
            .delete_pane(authenticated_peer_id, base_revision, delete.pane_id)?;
        Ok(Applied::Changed)
    }

    fn delete_tab(
        &mut self,
        authenticated_peer_id: &[u8],
        base_revision: u64,
        delete: DeleteTab,
    ) -> Result<Applied, LayoutError> {
        if delete.tab_id == 0 {
            return Err(LayoutError::InvalidSnapshot);
        }
        self.state
            .delete_tab(authenticated_peer_id, base_revision, delete.tab_id)?;
        Ok(Applied::Changed)
    }

    fn set_split_ratio(
        &mut self,
        authenticated_peer_id: &[u8],
        base_revision: u64,
        ratio: SetSplitRatio,
    ) -> Result<Applied, LayoutError> {
        let axis = protocol_axis(ratio.axis)?;
        let first_share_bps =
            u16::try_from(ratio.first_share_bps).map_err(|_| LayoutError::InvalidSplitRatio)?;
        self.state.set_split_ratio(
            authenticated_peer_id,
            base_revision,
            ratio.pane_id,
            axis,
            first_share_bps,
        )?;
        Ok(Applied::Changed)
    }

    fn update_pane_grids(
        &mut self,
        authenticated_peer_id: &[u8],
        base_revision: u64,
        update: UpdatePaneGrids,
    ) -> Result<Applied, LayoutError> {
        let grids = update
            .panes
            .into_iter()
            .map(|pane| {
                Ok((
                    pane.pane_id,
                    u16::try_from(pane.grid_rows).map_err(|_| LayoutError::InvalidGrid)?,
                    u16::try_from(pane.grid_cols).map_err(|_| LayoutError::InvalidGrid)?,
                ))
            })
            .collect::<Result<Vec<_>, LayoutError>>()?;
        self.state
            .update_pane_grids(authenticated_peer_id, base_revision, &grids)?;
        Ok(Applied::Changed)
    }

    fn rename_pane(
        &mut self,
        peer: &[u8],
        revision: u64,
        rename: RenamePane,
    ) -> Result<Applied, LayoutError> {
        if rename.pane_id == 0 {
            return Err(LayoutError::InvalidSnapshot);
        }
        self.state
            .rename_pane(peer, revision, rename.pane_id, rename.title)?;
        Ok(Applied::Changed)
    }

    fn rename_tab(
        &mut self,
        peer: &[u8],
        revision: u64,
        rename: RenameTab,
    ) -> Result<Applied, LayoutError> {
        if rename.tab_id == 0 {
            return Err(LayoutError::InvalidSnapshot);
        }
        self.state
            .rename_tab(peer, revision, rename.tab_id, rename.title)?;
        Ok(Applied::Changed)
    }

    fn set_pane_lock(
        &mut self,
        peer: &[u8],
        revision: u64,
        lock: SetPaneLock,
    ) -> Result<Applied, LayoutError> {
        if lock.pane_id == 0 {
            return Err(LayoutError::InvalidSnapshot);
        }
        self.state
            .set_pane_lock(peer, revision, lock.pane_id, lock.locked)?;
        Ok(Applied::Changed)
    }

    fn mark_pane_exited(
        &mut self,
        peer: &[u8],
        revision: u64,
        exited: MarkPaneExited,
    ) -> Result<Applied, LayoutError> {
        if exited.pane_id == 0 {
            return Err(LayoutError::InvalidSnapshot);
        }
        self.state
            .mark_pane_exited(peer, revision, exited.pane_id)?;
        Ok(Applied::Changed)
    }

    /// Seal one change into the ledger and publish the layout it produced.
    ///
    /// The entry is the record and the state is the checkpoint beside it: a member that has
    /// been following can verify the entry chains onto the last one it saw, and a member
    /// that just arrived can draw the state while it starts its own chain from here.
    fn layout_commit(
        &mut self,
        author_peer_id: Vec<u8>,
        kind: LedgerEntryKind,
        payload: Vec<u8>,
        author_signature: Vec<u8>,
    ) -> Result<LayoutCommit, CoordinatorError> {
        let state = self.protocol_layout_state()?;
        let entry = self
            .ledger
            .append(author_peer_id, kind, payload, author_signature);
        Ok(LayoutCommit {
            revision: state.revision,
            state: Some(state),
            entry: Some(entry),
        })
    }

    /// Seal a change the coordinator made on its own account.
    ///
    /// Nobody asked for these -- a connection dropped, a member moved to a new address --
    /// so there is no member signature to carry and the coordinator is honestly the author.
    fn membership_commit(
        &mut self,
        peer_id: Vec<u8>,
        event: MembershipEvent,
    ) -> Result<LayoutCommit, CoordinatorError> {
        let payload = MembershipRecord {
            peer_id,
            event: event as i32,
        }
        .encode_to_vec();
        let author = self.coordinator_peer_id.clone();
        self.layout_commit(author, LedgerEntryKind::Membership, payload, Vec::new())
    }

    /// Seal this takeover into the ledger.
    ///
    /// The layout does not change -- the room is looking at exactly what it was looking at a
    /// moment ago -- so the entry is the entire point. It is what makes the handover part of
    /// the record instead of something that happened to the session off the books, and it is
    /// what a member that reconnects later reads to find out the session changed hands while
    /// it was away.
    pub fn seal_coordinator_change(
        &mut self,
        record: &CoordinatorChangeRecord,
    ) -> Result<LayoutCommit, CoordinatorError> {
        let author = self.coordinator_peer_id.clone();
        self.layout_commit(
            author,
            LedgerEntryKind::CoordinatorChange,
            record.encode_to_vec(),
            Vec::new(),
        )
    }

    fn protocol_layout_state(&self) -> Result<LayoutState, CoordinatorError> {
        let snapshot = self.state.snapshot();
        SessionState::validate_snapshot(&snapshot)?;
        Ok(protocol_layout_state(snapshot))
    }

    fn membership_change(
        &mut self,
        peer_id: Vec<u8>,
        event: MembershipEvent,
        invalidated: Option<crate::layout::InvalidatedReservation>,
    ) -> Result<MembershipChange, CoordinatorError> {
        let invalidated_reservation = invalidated.and_then(|reservation| {
            self.reservations
                .remove(&reservation.reservation_id)
                .map(|context| {
                    targeted_reject(
                        reservation.creator_peer_id,
                        context.request_id,
                        LayoutRejectReason::Stale,
                    )
                })
        });
        Ok(MembershipChange {
            commit: self.membership_commit(peer_id, event)?,
            invalidated_reservation,
        })
    }

    fn prune_agent_rosters(&mut self) {
        self.agent_rosters.retain(|host_peer_id, roster| {
            if !self
                .state
                .members()
                .iter()
                .any(|member| member.peer_id == *host_peer_id)
            {
                return false;
            }
            roster.entries.retain(|entry| {
                // As on the client: an agent in no pane is a process on that
                // machine, so it survives every pane and goes when the member
                // that reported it does — which the check above already does.
                entry.pane_id == 0
                    || self
                        .state
                        .pane(entry.pane_id)
                        .is_some_and(|pane| pane.host_peer_id == *host_peer_id)
            });
            true
        });
    }
}

/// Sign a request the way the coordinator will check it: over the encoded message with the
/// signature field cleared, since a signature cannot cover itself.
fn sign_request(signer: &IntentSigner, mut request: LayoutRequest) -> LayoutRequest {
    request.author_signature = Vec::new();
    let signature = signer.sign(LedgerEntryKind::LayoutChange, &request.encode_to_vec());
    request.author_signature = signature;
    request
}

fn sign_ready(signer: &IntentSigner, mut ready: PaneReady) -> PaneReady {
    ready.author_signature = Vec::new();
    let signature = signer.sign(LedgerEntryKind::PaneReady, &ready.encode_to_vec());
    ready.author_signature = signature;
    ready
}

fn serialized_endpoint(
    peer_id: &[u8],
    endpoint_addr: EndpointAddr,
) -> Result<Vec<u8>, CoordinatorError> {
    if endpoint_addr.is_empty() {
        return Err(CoordinatorError::InvalidEndpointAddress);
    }
    if endpoint_addr.id.as_bytes() != peer_id {
        return Err(CoordinatorError::EndpointIdentityMismatch);
    }
    serde_json::to_vec(&endpoint_addr).map_err(CoordinatorError::EndpointSerialization)
}

fn targeted_reject(
    peer_id: Vec<u8>,
    request_id: u64,
    reason: LayoutRejectReason,
) -> TargetedLayoutReject {
    TargetedLayoutReject {
        peer_id,
        reject: LayoutReject {
            request_id,
            reason: reason as i32,
        },
    }
}

fn layout_error(error: CoordinatorError) -> LayoutError {
    match error {
        CoordinatorError::Layout(error) => error,
        CoordinatorError::EndpointIdentityMismatch
        | CoordinatorError::InvalidEndpointAddress
        | CoordinatorError::EndpointSerialization(_)
        | CoordinatorError::NotAMember => LayoutError::InvalidSnapshot,
    }
}

fn protocol_grid(rows: u32, cols: u32) -> Result<(u16, u16), LayoutError> {
    let rows = u16::try_from(rows).map_err(|_| LayoutError::InvalidGrid)?;
    let cols = u16::try_from(cols).map_err(|_| LayoutError::InvalidGrid)?;
    if rows == 0 || cols == 0 {
        return Err(LayoutError::InvalidGrid);
    }
    Ok((rows, cols))
}

fn protocol_axis(axis: Option<i32>) -> Result<Axis, LayoutError> {
    match axis.and_then(|axis| SplitAxis::try_from(axis).ok()) {
        Some(SplitAxis::LeftRight) => Ok(Axis::LeftRight),
        Some(SplitAxis::TopBottom) => Ok(Axis::TopBottom),
        None => Err(LayoutError::InvalidSnapshot),
    }
}

fn protocol_pane_position(position: Option<i32>) -> Result<LayoutNewPanePosition, LayoutError> {
    match position {
        None => Ok(LayoutNewPanePosition::Second),
        Some(value) if value == ProtocolNewPanePosition::Second as i32 => {
            Ok(LayoutNewPanePosition::Second)
        }
        Some(value) if value == ProtocolNewPanePosition::First as i32 => {
            Ok(LayoutNewPanePosition::First)
        }
        Some(_) => Err(LayoutError::InvalidSnapshot),
    }
}

/// What this process says it is when it joins or hosts a session.
///
/// Process-global because that is the shape of the fact: a p2pmux is either
/// running on a box that belongs to a fleet or it is not, and the answer cannot
/// differ between two sessions the same process is in. Threading it through
/// every `_with_display_name` variant would have bought nothing and doubled an
/// already wide API.
///
/// Default `Person`, so a caller that never sets it — every test, and any path
/// that has not read the pairing record — claims nothing.
static LOCAL_MEMBER_KIND: AtomicI32 = AtomicI32::new(WireMemberKind::Person as i32);

/// Declare what this process is. Called once at startup, before joining.
///
/// Note what this does *not* claim: not "I am one of your machines", only "I am
/// a machine that belongs to some fleet". Whose fleet is a question every peer
/// answers for itself against its own pairing record, and no message can
/// answer it for them.
pub fn set_local_member_kind(kind: LayoutMemberKind) {
    LOCAL_MEMBER_KIND.store(wire_member_kind(kind) as i32, Ordering::Relaxed);
}

pub fn local_member_kind() -> LayoutMemberKind {
    model_member_kind(LOCAL_MEMBER_KIND.load(Ordering::Relaxed))
}

/// What this process says about itself when it hosts a session.
///
/// The coordinator is a member too, and a member list that named every machine
/// but the one holding it would leave the fleet unable to recognize the
/// machine it is talking to.
fn local_identity(display_name: String, peer_id: &[u8]) -> crate::layout::MemberIdentity {
    crate::layout::MemberIdentity {
        display_name,
        kind: local_member_kind(),
        machine_id: crate::machine_id::machine_id(),
        machine_proof: crate::machine_id::prove(peer_id),
    }
}

/// The wire value for a member kind.
pub(crate) fn wire_member_kind(kind: LayoutMemberKind) -> WireMemberKind {
    match kind {
        LayoutMemberKind::Unspecified => WireMemberKind::Unspecified,
        LayoutMemberKind::Person => WireMemberKind::Person,
        LayoutMemberKind::Machine => WireMemberKind::Machine,
    }
}

/// The model value for a wire member kind, treating anything unrecognized as no
/// answer at all.
///
/// Deliberately not an error the way an unknown split axis is. A value this
/// build does not know can only have come from a peer that knows more kinds
/// than it does, and refusing the whole member list over it would turn a future
/// release into an incompatibility. Reading it as "said nothing" leaves that
/// member exactly where an older peer would have left it.
fn model_member_kind(kind: i32) -> LayoutMemberKind {
    match WireMemberKind::try_from(kind) {
        Ok(WireMemberKind::Machine) => LayoutMemberKind::Machine,
        Ok(WireMemberKind::Person) => LayoutMemberKind::Person,
        Ok(WireMemberKind::Unspecified) | Err(_) => LayoutMemberKind::Unspecified,
    }
}

/// The reservation as the peer that has to act on it needs to see it.
///
/// `request_id`, `base_revision` and the grid are copied in because the host
/// may be a machine that never saw the request: a peer asked to open a terminal
/// has nothing of its own to look them up in.
fn protocol_reservation(
    reservation: crate::layout::PaneReservation,
    request_id: u64,
    base_revision: u64,
    command: Vec<String>,
) -> PaneReservation {
    PaneReservation {
        reservation_id: reservation.reservation_id,
        pane_id: reservation.pane_id,
        tab_id: reservation.tab_id,
        host_peer_id: reservation.host_peer_id,
        grid_rows: u32::from(reservation.grid_rows),
        grid_cols: u32::from(reservation.grid_cols),
        request_id,
        base_revision,
        command,
    }
}

fn protocol_layout_state(snapshot: LayoutSnapshot) -> LayoutState {
    LayoutState {
        revision: snapshot.revision,
        members: snapshot
            .members
            .into_iter()
            .map(|member| MemberDescriptor {
                peer_id: member.peer_id,
                endpoint_addr: member.endpoint_addr,
                display_name: member.display_name,
                member_kind: wire_member_kind(member.kind) as i32,
                machine_id: member.machine_id,
                machine_proof: member.machine_proof,
            })
            .collect(),
        panes: snapshot
            .panes
            .into_values()
            .map(|pane| PaneDescriptor {
                pane_id: pane.pane_id,
                host_peer_id: pane.host_peer_id,
                grid_rows: u32::from(pane.grid_rows),
                grid_cols: u32::from(pane.grid_cols),
                title: pane.title,
                locked: pane.locked,
                exited: pane.exited,
            })
            .collect(),
        tabs: snapshot
            .tabs
            .into_iter()
            .map(|tab| TabDescriptor {
                tab_id: tab.tab_id,
                root: Some(protocol_node(tab.root)),
                title: tab.title,
            })
            .collect(),
    }
}

/// Converts an authoritative wire layout into the I/O-free model consumed by the renderer.
///
/// The conversion deliberately reuses the same validation as coordinator state so a malformed
/// peer message can never become a partially rendered local layout.
pub fn layout_snapshot_from_state(state: &LayoutState) -> Result<LayoutSnapshot, LayoutError> {
    let members = state
        .members
        .iter()
        .map(|member| {
            // Verified here, on the machine that is about to act on it, rather
            // than taken from the coordinator on trust. A coordinator can drop
            // a machine id — which costs that member its marker and grants
            // nothing — but it cannot mint one.
            let identity = crate::layout::MemberIdentity {
                display_name: member.display_name.clone(),
                kind: model_member_kind(member.member_kind),
                machine_id: member.machine_id.clone(),
                machine_proof: member.machine_proof.clone(),
            }
            .verified_for(&member.peer_id);
            Member {
                peer_id: member.peer_id.clone(),
                endpoint_addr: member.endpoint_addr.clone(),
                display_name: identity.display_name,
                kind: identity.kind,
                machine_id: identity.machine_id,
                machine_proof: identity.machine_proof,
            }
        })
        .collect();
    let panes = state
        .panes
        .iter()
        .map(|pane| {
            let (grid_rows, grid_cols) = protocol_grid(pane.grid_rows, pane.grid_cols)?;
            Ok((
                pane.pane_id,
                Pane {
                    pane_id: pane.pane_id,
                    host_peer_id: pane.host_peer_id.clone(),
                    locked: pane.locked,
                    exited: pane.exited,
                    grid_rows,
                    grid_cols,
                    title: pane.title.clone(),
                },
            ))
        })
        .collect::<Result<_, LayoutError>>()?;
    let tabs = state
        .tabs
        .iter()
        .map(|tab| {
            Ok(Tab {
                tab_id: tab.tab_id,
                root: layout_node_from_protocol(
                    tab.root.as_ref().ok_or(LayoutError::InvalidSnapshot)?,
                )?,
                title: tab.title.clone(),
            })
        })
        .collect::<Result<_, LayoutError>>()?;
    let snapshot = LayoutSnapshot {
        revision: state.revision,
        members,
        tabs,
        panes,
    };
    SessionState::validate_snapshot(&snapshot)?;
    Ok(snapshot)
}

fn layout_node_from_protocol(node: &LayoutNode) -> Result<Node, LayoutError> {
    match (&node.leaf_pane_id, &node.split) {
        (Some(pane_id), None) if *pane_id != 0 => Ok(Node::Leaf { pane_id: *pane_id }),
        (None, Some(split)) => Ok(Node::Split {
            axis: protocol_axis(split.axis)?,
            first_share_bps: split
                .first_share_bps
                .map(|share| u16::try_from(share).map_err(|_| LayoutError::InvalidSnapshot))
                .transpose()?
                .unwrap_or(crate::layout::DEFAULT_FIRST_SHARE_BPS),
            first: Box::new(layout_node_from_protocol(
                split.first.as_ref().ok_or(LayoutError::InvalidSnapshot)?,
            )?),
            second: Box::new(layout_node_from_protocol(
                split.second.as_ref().ok_or(LayoutError::InvalidSnapshot)?,
            )?),
        }),
        _ => Err(LayoutError::InvalidSnapshot),
    }
}

fn protocol_node(node: Node) -> LayoutNode {
    match node {
        Node::Leaf { pane_id } => LayoutNode {
            leaf_pane_id: Some(pane_id),
            split: None,
        },
        Node::Split {
            axis,
            first_share_bps,
            first,
            second,
        } => LayoutNode {
            leaf_pane_id: None,
            split: Some(Box::new(LayoutSplit {
                axis: Some(match axis {
                    Axis::LeftRight => SplitAxis::LeftRight as i32,
                    Axis::TopBottom => SplitAxis::TopBottom as i32,
                }),
                first: Some(protocol_node(*first)),
                second: Some(protocol_node(*second)),
                first_share_bps: Some(u32::from(first_share_bps)),
            })),
        },
    }
}

fn reject(request_id: u64, reason: LayoutRejectReason) -> CoordinatorResponse {
    CoordinatorResponse::Reject(LayoutReject {
        request_id,
        reason: reason as i32,
    })
}

/// Which machine a create request named, defaulting to the one that asked.
///
/// An empty target is what every caller meant before panes could be opened
/// elsewhere, and it still means the same thing, so an older peer's request
/// keeps working unchanged.
fn target_peer<'a>(requester: &'a [u8], target: &'a [u8]) -> &'a [u8] {
    if target.is_empty() { requester } else { target }
}

fn reject_reason(error: &LayoutError) -> LayoutRejectReason {
    match error {
        LayoutError::StaleRevision { .. } | LayoutError::RevisionExhausted => {
            LayoutRejectReason::Stale
        }
        LayoutError::NotPaneHost { .. } | LayoutError::NotMember => LayoutRejectReason::NotHost,
        LayoutError::NotTabHost { .. } => LayoutRejectReason::MixedTab,
        // Not a reason each: one an older peer does not know would end its
        // connection. The peer that asked can tell which of these it was.
        LayoutError::TabLimit
        | LayoutError::MemberLimit
        | LayoutError::PaneLimit
        | LayoutError::SplitDepthLimit
        | LayoutError::IdExhausted => LayoutRejectReason::Limit,
        LayoutError::UnknownPane { .. }
        | LayoutError::NoMatchingSplit { .. }
        | LayoutError::UnknownTab { .. } => LayoutRejectReason::UnknownId,
        LayoutError::LastPaneInTab { .. } | LayoutError::LastTab => {
            LayoutRejectReason::LastPaneOrTab
        }
        LayoutError::UnknownTarget => LayoutRejectReason::UnknownTarget,
        LayoutError::ReservationPending
        | LayoutError::UnknownReservation { .. }
        | LayoutError::ReservationCreatorMismatch
        | LayoutError::ReservationInvalid => LayoutRejectReason::ReservationFailure,
        LayoutError::InvalidPeerId
        | LayoutError::InvalidEndpointAddress
        | LayoutError::InvalidDisplayName
        | LayoutError::InvalidTitle
        | LayoutError::InvalidGrid
        | LayoutError::InvalidSplitRatio
        | LayoutError::AlreadyMember
        | LayoutError::InvalidSnapshot
        | LayoutError::ConflictingSnapshotRevision { .. } => LayoutRejectReason::Malformed,
    }
}

#[derive(Clone)]
pub struct HostPaneChannels {
    pub pane_id: Vec<u8>,
    pub host_peer_id: Vec<u8>,
    pub screen_rx: watch::Receiver<ScreenFrame>,
    pub lease_rx: watch::Receiver<LeaseState>,
    pub control_tx: mpsc::Sender<HostControlEvent>,
}

#[derive(Debug)]
pub enum HostControlEvent {
    Input {
        peer_id: Vec<u8>,
        input: Input,
    },
    TakeControl {
        peer_id: Vec<u8>,
        request: TakeControl,
    },
    ReleaseControl {
        peer_id: Vec<u8>,
    },
    /// Somebody is scrolling back through this pane from another machine.
    ReadHistory {
        reply: oneshot::Sender<Box<FrozenHistory>>,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub enum ScreenSendPlan {
    Snapshot,
    Delta,
}

pub fn screen_send_plan(
    last_sent_sequence: u64,
    frame: &ScreenFrame,
    heartbeat_due: bool,
) -> ScreenSendPlan {
    if heartbeat_due || last_sent_sequence != frame.base_sequence {
        ScreenSendPlan::Snapshot
    } else {
        ScreenSendPlan::Delta
    }
}

#[derive(Debug)]
pub enum GuestEvent {
    ScreenSnapshot(Snapshot),
    ScreenDelta(Delta),
    ScreenGap {
        expected_base: Option<u64>,
        received_base: u64,
    },
    Lease(ControlLease),
    Disconnected,
}

#[derive(Clone)]
pub struct GuestControlSender {
    peer_id: Vec<u8>,
    pane_id: Vec<u8>,
    control_tx: mpsc::Sender<GuestControlCommand>,
}

enum GuestControlCommand {
    TakeControl(u64),
    Input(u64, Vec<u8>),
    ReleaseControl,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ControlQueueError {
    Full,
    Closed,
}

impl GuestControlSender {
    pub fn try_take_control(&self, known_lease_epoch: u64) -> Result<(), ControlQueueError> {
        self.control_tx
            .try_send(GuestControlCommand::TakeControl(known_lease_epoch))
            .map_err(queue_error)
    }

    pub fn try_input(&self, lease_epoch: u64, data: Vec<u8>) -> Result<(), ControlQueueError> {
        self.control_tx
            .try_send(GuestControlCommand::Input(lease_epoch, data))
            .map_err(queue_error)
    }

    pub fn try_release_control(&self) -> Result<(), ControlQueueError> {
        self.control_tx
            .try_send(GuestControlCommand::ReleaseControl)
            .map_err(queue_error)
    }

    pub fn peer_id(&self) -> &[u8] {
        &self.peer_id
    }
    pub fn pane_id(&self) -> &[u8] {
        &self.pane_id
    }
}

fn queue_error<T>(error: mpsc::error::TrySendError<T>) -> ControlQueueError {
    match error {
        mpsc::error::TrySendError::Full(_) => ControlQueueError::Full,
        mpsc::error::TrySendError::Closed(_) => ControlQueueError::Closed,
    }
}

pub struct GuestPane {
    pub pane_id: Vec<u8>,
    pub host_peer_id: Vec<u8>,
    pub events: mpsc::Receiver<GuestEvent>,
    pub controls: GuestControlSender,
    transport: Transport,
    connection: Connection,
    close_transport: bool,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl GuestPane {
    pub async fn shutdown(mut self) {
        for task in &self.tasks {
            task.abort();
        }
        while let Some(task) = self.tasks.pop() {
            let _ = task.await;
        }
        self.connection.close(0u8.into(), b"");
        if self.close_transport {
            self.transport.close().await;
        }
    }
}

impl GuestPane {
    /// Where to read this pane's scrollback from.
    pub(crate) fn history_pages(&self) -> HistoryPages {
        HistoryPages {
            transport: self.transport.clone(),
            connection: self.connection.clone(),
            peer_id: self.controls.peer_id.clone(),
            pane_id: self.pane_id.clone(),
            host_peer_id: self.host_peer_id.clone(),
        }
    }
}

/// A pane on another machine whose history can be asked for.
pub(crate) struct HistoryPages {
    transport: Transport,
    connection: Connection,
    peer_id: Vec<u8>,
    pane_id: Vec<u8>,
    host_peer_id: Vec<u8>,
}

impl HistoryPages {
    /// Start one look back through it, with the newest `rows` rows on their way.
    pub(crate) fn fetch(self, rows: u64) -> RemoteHistory {
        let (wanted, wanted_rx) = watch::channel(rows);
        let (pages_tx, pages) = mpsc::channel(4);
        let task = tokio::spawn(async move {
            // However it ends, the node finds out by the channel closing.
            let _ = self.read(wanted_rx, pages_tx).await;
            crate::io_wait::pulse();
        });
        RemoteHistory {
            wanted,
            pages,
            task,
        }
    }

    async fn read(
        self,
        mut wanted: watch::Receiver<u64>,
        pages: mpsc::Sender<HistoryPage>,
    ) -> Result<(), SessionError> {
        let (mut writer, mut reader) = self.transport.open_framed_bi(&self.connection).await?;
        let mut received = 0;
        // The pane's visible rows and its scrollback, once the first page has said.
        let mut size = None;
        let lacks = |rows: u64, received: u64, size: Option<(u64, u64)>| {
            size.is_none_or(|(visible, total)| received < visible.saturating_add(rows.min(total)))
        };
        loop {
            let rows = *wanted.borrow_and_update();
            // Pages run past what was asked for, so this may be here already, and then the host
            // has nothing to answer with.
            if lacks(rows, received, size) {
                writer
                    .write_next(&Envelope {
                        version: PROTOCOL_VERSION,
                        sender_peer_id: self.peer_id.clone(),
                        body: Some(envelope::Body::HistoryRequest(HistoryRequest {
                            pane_id: self.pane_id.clone(),
                            rows,
                        })),
                    })
                    .await?;
            }
            while lacks(rows, received, size) {
                let Some(envelope) = reader.read_next().await? else {
                    return Ok(());
                };
                let page = match envelope.body {
                    Some(envelope::Body::HistoryPage(page))
                        if envelope.sender_peer_id == self.host_peer_id
                            && page.pane_id == self.pane_id
                            && !page.rows.is_empty() =>
                    {
                        page
                    }
                    _ => return Err(SessionError::InvalidPostWelcome),
                };
                received += page.rows.len() as u64;
                size.get_or_insert((u64::from(page.grid_rows), page.total_rows));
                if pages.send(page).await.is_err() {
                    return Ok(());
                }
                crate::io_wait::pulse();
            }
            if !lacks(u64::MAX, received, size) || wanted.changed().await.is_err() {
                return Ok(());
            }
        }
    }
}

/// One look back through a pane on another machine. Dropping it ends it on both.
pub(crate) struct RemoteHistory {
    wanted: watch::Sender<u64>,
    pages: mpsc::Receiver<HistoryPage>,
    task: tokio::task::JoinHandle<()>,
}

impl RemoteHistory {
    /// Have the newest `rows` rows sent, unless what was asked for already is within `slack`.
    pub(crate) fn want(&self, rows: u64, slack: u64) {
        self.wanted.send_if_modified(|wanted| {
            let further = rows > wanted.saturating_add(slack);
            if further {
                *wanted = rows;
            }
            further
        });
    }

    pub(crate) fn next_page(&mut self) -> Option<HistoryPage> {
        self.pages.try_recv().ok()
    }

    /// Whether no more will come: the host has sent everything, or is gone.
    pub(crate) fn ended(&self) -> bool {
        self.pages.is_closed() && self.pages.is_empty()
    }
}

impl Drop for RemoteHistory {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Canonical on-stream representation for a layout pane ID.
pub fn pane_wire_id(pane_id: u64) -> Vec<u8> {
    pane_id.to_be_bytes().to_vec()
}

/// Direct pane service for one session member. Its roster is updated from the authoritative
/// layout state before it accepts subscriptions.
#[derive(Clone)]
pub struct PaneServer {
    transport: Transport,
    session_id: Vec<u8>,
    local_peer_id: Vec<u8>,
    registry: Arc<Mutex<PaneRegistry>>,
    next_subscription_id: Arc<AtomicU64>,
    service_errors: broadcast::Sender<SessionServiceError>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionServiceError {
    PaneConnection,
    IncomingDispatcherConnection,
}

#[derive(Default)]
struct PaneRegistry {
    members: BTreeMap<Vec<u8>, EndpointAddr>,
    panes: BTreeMap<u64, HostPaneChannels>,
    subscriptions: BTreeMap<u64, BTreeMap<u64, PaneSubscription>>,
}

struct PaneSubscription {
    connection: Connection,
    peer_id: Vec<u8>,
    active: Arc<AtomicBool>,
}

impl PaneServer {
    pub fn from_host_session(host: &HostSession) -> Self {
        let (service_errors, _) = broadcast::channel(32);
        Self {
            transport: host.transport.clone(),
            session_id: host.ticket.session_id().to_vec(),
            local_peer_id: host.transport.endpoint_id().as_bytes().to_vec(),
            registry: Arc::new(Mutex::new(PaneRegistry::default())),
            next_subscription_id: Arc::new(AtomicU64::new(1)),
            service_errors,
        }
    }

    pub fn new(transport: Transport, session_id: Vec<u8>) -> Result<Self, SessionError> {
        if session_id.is_empty() {
            return Err(SessionError::InvalidPostWelcome);
        }
        let (service_errors, _) = broadcast::channel(32);
        Ok(Self {
            local_peer_id: transport.endpoint_id().as_bytes().to_vec(),
            transport,
            session_id,
            registry: Arc::new(Mutex::new(PaneRegistry::default())),
            next_subscription_id: Arc::new(AtomicU64::new(1)),
            service_errors,
        })
    }

    /// Receives unexpected service failures; malformed and unauthenticated peers are rejected
    /// without creating operational noise.
    pub fn subscribe_errors(&self) -> broadcast::Receiver<SessionServiceError> {
        self.service_errors.subscribe()
    }

    fn report_service_result(
        &self,
        source: SessionServiceError,
        result: &Result<(), SessionError>,
    ) {
        if result
            .as_ref()
            .is_err_and(|error| !expected_service_error(error))
        {
            let _ = self.service_errors.send(source);
        }
    }

    pub fn add_member(
        &self,
        peer_id: Vec<u8>,
        endpoint_addr: EndpointAddr,
    ) -> Result<(), SessionError> {
        if peer_id.is_empty() || endpoint_addr.is_empty() || peer_id != endpoint_addr.id.as_bytes()
        {
            return Err(SessionError::InvalidPostWelcome);
        }
        self.registry
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .members
            .insert(peer_id, endpoint_addr);
        Ok(())
    }

    pub fn replace_members(
        &self,
        members: Vec<(Vec<u8>, EndpointAddr)>,
    ) -> Result<(), SessionError> {
        let mut next = BTreeMap::new();
        for (peer_id, endpoint_addr) in members {
            if peer_id.is_empty()
                || endpoint_addr.is_empty()
                || peer_id != endpoint_addr.id.as_bytes()
            {
                return Err(SessionError::InvalidPostWelcome);
            }
            next.insert(peer_id, endpoint_addr);
        }
        let revoked = {
            let mut registry = self.registry.lock().map_err(|_| SessionError::PeerTask)?;
            registry.members = next.clone();
            let mut revoked = Vec::new();
            for subscribers in registry.subscriptions.values_mut() {
                subscribers.retain(|_, subscription| {
                    if next.contains_key(&subscription.peer_id) {
                        true
                    } else {
                        subscription.active.store(false, Ordering::Release);
                        revoked.push(subscription.connection.clone());
                        false
                    }
                });
            }
            registry
                .subscriptions
                .retain(|_, subscribers| !subscribers.is_empty());
            revoked
        };
        for connection in revoked {
            connection.close(0u8.into(), b"member departed");
        }
        Ok(())
    }

    /// Replaces the admission roster from a verified authoritative layout commit. The caller's
    /// layout reconciler is responsible for invoking this before accepting new direct panes.
    pub fn replace_roster_from_layout(&self, state: &LayoutState) -> Result<(), SessionError> {
        let members = state
            .members
            .iter()
            .map(|member| {
                serde_json::from_slice(&member.endpoint_addr)
                    .map(|endpoint_addr| (member.peer_id.clone(), endpoint_addr))
                    .map_err(|_| SessionError::InvalidPostWelcome)
            })
            .collect::<Result<Vec<(Vec<u8>, EndpointAddr)>, _>>();
        let members = members?;
        self.replace_members(members)
    }

    pub fn register_pane(
        &self,
        descriptor: PaneDescriptor,
        channels: HostPaneChannels,
    ) -> Result<(), SessionError> {
        if descriptor.pane_id == 0
            || descriptor.host_peer_id != self.local_peer_id
            || channels.host_peer_id != self.local_peer_id
            || channels.pane_id != pane_wire_id(descriptor.pane_id)
        {
            return Err(SessionError::InvalidPostWelcome);
        }
        self.registry
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .panes
            .insert(descriptor.pane_id, channels);
        Ok(())
    }

    /// Registers a locally hosted pane after its PTY is ready; the reconciler must remove it when
    /// a later authoritative commit deletes the pane.
    pub fn register_local_pane(
        &self,
        descriptor: PaneDescriptor,
        channels: HostPaneChannels,
    ) -> Result<(), SessionError> {
        self.register_pane(descriptor, channels)
    }

    pub fn remove_pane(&self, pane_id: u64) -> Result<Option<HostPaneChannels>, SessionError> {
        let (pane, subscriptions) = {
            let mut registry = self.registry.lock().map_err(|_| SessionError::PeerTask)?;
            (
                registry.panes.remove(&pane_id),
                registry.subscriptions.remove(&pane_id),
            )
        };
        for subscription in subscriptions
            .into_iter()
            .flat_map(|subscribers| subscribers.into_values())
        {
            subscription.active.store(false, Ordering::Release);
            subscription.connection.close(0u8.into(), b"pane removed");
        }
        Ok(pane)
    }

    pub fn remove_local_pane(
        &self,
        pane_id: u64,
    ) -> Result<Option<HostPaneChannels>, SessionError> {
        self.remove_pane(pane_id)
    }

    /// Reports whether this member is currently serving the pane. Runtime lifecycle checks use
    /// this to verify that a committed deletion revokes direct subscriptions before PTY teardown.
    pub fn has_registered_pane(&self, pane_id: u64) -> Result<bool, SessionError> {
        Ok(self
            .registry
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .panes
            .contains_key(&pane_id))
    }

    pub async fn accept_one(&self) -> Result<(), SessionError> {
        let incoming = self.transport.accept_incoming().await?;
        self.serve_incoming(incoming).await
    }

    /// Owns an endpoint accept loop and keeps each pane subscription independent from later
    /// arrivals. A runtime that multiplexes layout joins and panes should use
    /// [`IncomingDispatcher`] instead of starting this loop alongside another acceptor.
    pub async fn accept_loop(&self) -> Result<(), SessionError> {
        self.accept_loop_with_timeout(HANDSHAKE_TIMEOUT).await
    }

    /// Testable accept-loop variant. Idle accept timeouts are retried; closure and other
    /// transport errors end the loop.
    pub async fn accept_loop_with_timeout(
        &self,
        accept_timeout: Duration,
    ) -> Result<(), SessionError> {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                incoming = self.transport.accept_incoming_with_timeout(accept_timeout) => {
                    let incoming = match incoming {
                        Ok(incoming) => incoming,
                        Err(TransportError::TimedOut("incoming accept")) => continue,
                        Err(error) => return Err(error.into()),
                    };
                    let server = self.clone();
                    tasks.spawn(async move {
                        let result = server.serve_incoming(incoming).await;
                        server.report_service_result(SessionServiceError::PaneConnection, &result);
                    });
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
    }

    pub async fn serve_incoming(&self, incoming: Incoming) -> Result<(), SessionError> {
        let connection = timeout(HANDSHAKE_TIMEOUT, incoming)
            .await
            .map_err(|_| SessionError::TimedOut("incoming pane connection"))?
            .map_err(SessionError::Incoming)?;
        self.transport.observe(&connection);
        let result = self.serve_connection(&connection).await;
        if result.is_err() {
            connection.close(0u8.into(), b"");
        }
        result
    }

    async fn serve_connection(&self, connection: &Connection) -> Result<(), SessionError> {
        let (_subscribe_writer, mut subscribe_reader) =
            self.transport.accept_bi(connection).await?;
        let envelope = self.transport.read_frame(&mut subscribe_reader).await?;
        self.serve_subscribe_connection(connection, envelope).await
    }

    async fn serve_subscribe_connection(
        &self,
        connection: &Connection,
        envelope: Envelope,
    ) -> Result<(), SessionError> {
        let remote_peer_id = connection.remote_id().as_bytes().to_vec();
        let subscribe = match envelope.body {
            Some(envelope::Body::PaneSubscribe(subscribe)) => subscribe,
            _ => return Err(SessionError::InvalidPostWelcome),
        };
        if envelope.sender_peer_id != remote_peer_id
            || subscribe.peer_id != remote_peer_id
            || subscribe.session_id != self.session_id
        {
            return Err(SessionError::UnauthenticatedPeer);
        }
        let subscription_id = self.next_subscription_id.fetch_add(1, Ordering::Relaxed);
        if subscription_id == 0 {
            return Err(SessionError::PeerTask);
        }
        let active = Arc::new(AtomicBool::new(true));
        let pane = {
            let mut registry = self.registry.lock().map_err(|_| SessionError::PeerTask)?;
            if !registry.members.contains_key(&remote_peer_id) {
                return Err(SessionError::UnauthenticatedPeer);
            }
            let pane = registry
                .panes
                .get(&subscribe.pane_id)
                .cloned()
                .ok_or(SessionError::InvalidPostWelcome)?;
            registry
                .subscriptions
                .entry(subscribe.pane_id)
                .or_default()
                .insert(
                    subscription_id,
                    PaneSubscription {
                        connection: connection.clone(),
                        peer_id: remote_peer_id.clone(),
                        active: active.clone(),
                    },
                );
            pane
        };
        if pane.host_peer_id != self.local_peer_id
            || pane.pane_id != pane_wire_id(subscribe.pane_id)
        {
            return Err(SessionError::InvalidPostWelcome);
        }
        let result =
            serve_direct_pane_streams(&self.transport, connection, remote_peer_id, pane, active)
                .await;
        if let Ok(mut registry) = self.registry.lock()
            && let Some(subscribers) = registry.subscriptions.get_mut(&subscribe.pane_id)
        {
            subscribers.remove(&subscription_id);
            if subscribers.is_empty() {
                registry.subscriptions.remove(&subscribe.pane_id);
            }
        }
        if is_normal_peer_disconnect(&result) {
            Ok(())
        } else {
            result
        }
    }

    pub async fn close(&self) {
        self.transport.close().await;
    }
}

impl Drop for GuestPane {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.connection.close(0u8.into(), b"");
    }
}

#[derive(Clone)]
pub struct HostSession {
    transport: Transport,
    ticket: JoinTicket,
    address_ready: bool,
    session_name: String,
    coordinator_epoch: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JoinReceipt {
    pub session_id: Vec<u8>,
    pub admitted_peer_id: Vec<u8>,
    pub coordinator_peer_id: Vec<u8>,
    pub endpoint_addr: EndpointAddr,
    pub display_name: String,
    /// What the joiner said about itself, passed straight through to the member
    /// list so that every client can ask its own pairing record whether that
    /// claim belongs to a machine it owns.
    pub identity: crate::layout::MemberIdentity,
    pub session_name: String,
    /// How many takeovers this session has been through, so a joiner knows which
    /// coordinator's signatures to expect without having to read the history it missed.
    pub coordinator_epoch: u64,
    /// Whether the joiner presented this fleet's standing enrolment secret.
    ///
    /// Checked here, at the one point the secret is visible, and carried on as
    /// a yes or no — so nothing downstream holds the secret or can be confused
    /// about what it proved. See `pairing::EnrolToken`.
    pub enrolled: bool,
}

#[derive(Debug)]
pub enum SessionError {
    Transport(TransportError),
    Ticket(TicketError),
    Incoming(ConnectingError),
    TimedOut(&'static str),
    InvalidJoin,
    InvalidJoinEndpointAddress,
    InvalidWelcome,
    UnauthenticatedPeer,
    InvalidPostWelcome,
    PeerTask,
    SessionFull,
    SessionLocked,
    MembershipRevoked,
    JoinRefused,
    /// The host answered, and then closed the connection without a word.
    HungUp,
    Coordinator(CoordinatorError),
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(formatter, "transport error: {error}"),
            Self::Ticket(error) => write!(formatter, "ticket error: {error}"),
            Self::Incoming(error) => write!(formatter, "incoming handshake failed: {error}"),
            Self::TimedOut(operation) => write!(formatter, "session {operation} timed out"),
            Self::InvalidJoin => formatter.write_str("invalid Join handshake message"),
            Self::InvalidJoinEndpointAddress => {
                formatter.write_str("Join endpoint address is malformed or does not match the peer")
            }
            Self::InvalidWelcome => formatter.write_str("invalid Welcome handshake message"),
            Self::UnauthenticatedPeer => {
                formatter.write_str("handshake peer identity did not match")
            }
            Self::InvalidPostWelcome => formatter.write_str("invalid post-Welcome message"),
            Self::PeerTask => formatter.write_str("peer stream task stopped unexpectedly"),
            Self::SessionFull => {
                write!(formatter, "this session is full ({MAX_MEMBERS} members)")
            }
            Self::SessionLocked => {
                formatter.write_str("this session is locked; ask the host to unlock it")
            }
            Self::MembershipRevoked => {
                formatter.write_str("the host removed this device from the session")
            }
            Self::JoinRefused => formatter.write_str("the session coordinator refused the join"),
            Self::HungUp => formatter.write_str("the session host hung up without saying why"),
            Self::Coordinator(error) => write!(formatter, "layout coordinator error: {error}"),
        }
    }
}

impl Error for SessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::Ticket(error) => Some(error),
            Self::Incoming(error) => Some(error),
            Self::TimedOut(_)
            | Self::InvalidJoin
            | Self::InvalidJoinEndpointAddress
            | Self::InvalidWelcome
            | Self::UnauthenticatedPeer
            | Self::InvalidPostWelcome
            | Self::PeerTask
            | Self::SessionFull
            | Self::SessionLocked
            | Self::MembershipRevoked
            | Self::JoinRefused
            | Self::HungUp => None,
            Self::Coordinator(error) => Some(error),
        }
    }
}

impl From<TransportError> for SessionError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<CoordinatorError> for SessionError {
    fn from(error: CoordinatorError) -> Self {
        Self::Coordinator(error)
    }
}

impl HostSession {
    pub async fn create() -> Result<Self, SessionError> {
        Self::create_with_session_name(String::new()).await
    }

    pub async fn create_with_session_name(session_name: String) -> Result<Self, SessionError> {
        let transport = Transport::bind().await?;
        let ticket = match JoinTicket::mint(transport.endpoint_addr()) {
            Ok(ticket) => ticket,
            // A just-bound endpoint normally has a direct address immediately.
            // Only the narrow no-address case waits for discovery before the
            // initial ticket can be minted.
            Err(TicketError::MissingAddresses) => {
                transport.wait_until_online().await;
                JoinTicket::mint(transport.endpoint_addr()).map_err(SessionError::Ticket)?
            }
            Err(error) => return Err(SessionError::Ticket(error)),
        };
        Ok(Self {
            transport,
            ticket,
            address_ready: true,
            session_name,
            coordinator_epoch: 0,
        })
    }

    pub fn from_transport(transport: Transport) -> Result<Self, SessionError> {
        Self::from_transport_with_session_name(transport, String::new())
    }

    pub fn from_transport_with_session_name(
        transport: Transport,
        session_name: String,
    ) -> Result<Self, SessionError> {
        let ticket = JoinTicket::mint(transport.endpoint_addr()).map_err(SessionError::Ticket)?;
        Ok(Self {
            transport,
            ticket,
            address_ready: true,
            session_name,
            coordinator_epoch: 0,
        })
    }

    /// The host end of a session that already existed, taken over by this endpoint.
    ///
    /// The session id is carried across rather than minted, because every live pane
    /// subscription is keyed on it: a successor that invented a new one would be a new
    /// session that happened to have the same people in it. What changes is the address the
    /// ticket points at, which is this endpoint now, and the epoch that says so.
    pub fn resume_with_session_name(
        transport: Transport,
        session_id: Vec<u8>,
        session_name: String,
        coordinator_epoch: u64,
    ) -> Result<Self, SessionError> {
        let ticket = JoinTicket::from_parts(session_id, transport.endpoint_addr())
            .map_err(SessionError::Ticket)?;
        Ok(Self {
            transport,
            ticket,
            address_ready: true,
            session_name,
            coordinator_epoch,
        })
    }

    pub fn session_name(&self) -> &str {
        &self.session_name
    }

    pub fn set_session_name(&mut self, name: &str) {
        self.session_name = name.to_owned();
    }

    pub fn ticket(&self) -> &JoinTicket {
        &self.ticket
    }

    /// How many takeovers this session has been through, stamped into every welcome.
    pub fn coordinator_epoch(&self) -> u64 {
        self.coordinator_epoch
    }

    pub fn address_ready(&self) -> bool {
        self.address_ready
    }

    /// Wait for discovery after the local session is already usable, then keep
    /// its existing secret while replacing a changed endpoint address.
    pub async fn refresh_ticket_after_online(
        &mut self,
    ) -> Result<Option<JoinTicket>, SessionError> {
        if !self.transport.wait_until_online().await {
            return Ok(None);
        }
        self.address_ready = true;
        let ticket = JoinTicket::from_parts(
            self.ticket.session_id().to_vec(),
            self.transport.endpoint_addr(),
        )
        .map_err(SessionError::Ticket)?;
        if ticket.endpoint_addr() == self.ticket.endpoint_addr() {
            return Ok(None);
        }
        self.ticket = ticket.clone();
        Ok(Some(ticket))
    }

    pub async fn accept_incoming(&self) -> Result<Incoming, SessionError> {
        self.transport.accept_incoming().await.map_err(Into::into)
    }

    pub async fn handle_incoming(&self, incoming: Incoming) -> Result<JoinReceipt, SessionError> {
        let connection = timeout(HANDSHAKE_TIMEOUT, incoming)
            .await
            .map_err(|_| SessionError::TimedOut("incoming connection"))?
            .map_err(SessionError::Incoming)?;
        self.transport.observe(&connection);
        match self.handshake_connection(&connection).await {
            Ok(receipt) => {
                let _ = timeout(HANDSHAKE_TIMEOUT, connection.closed()).await;
                Ok(receipt)
            }
            Err(error) => {
                connection.close(0u8.into(), b"");
                Err(error)
            }
        }
    }

    pub async fn accept_one_join(&self) -> Result<JoinReceipt, SessionError> {
        let incoming = self.accept_incoming().await?;
        self.handle_incoming(incoming).await
    }

    /// Compatibility entry point for serving direct layout panes from a coordinator host.
    pub fn pane_server(&self) -> PaneServer {
        PaneServer::from_host_session(self)
    }

    pub async fn close(&self) {
        self.transport.close().await;
    }

    pub async fn serve_peer(
        &self,
        incoming: Incoming,
        pane: HostPaneChannels,
    ) -> Result<(), SessionError> {
        if pane.pane_id.as_slice() != DEFAULT_PANE_ID
            || pane.host_peer_id.as_slice() != self.transport.endpoint_id().as_bytes()
        {
            return Err(SessionError::InvalidPostWelcome);
        }
        let connection = timeout(HANDSHAKE_TIMEOUT, incoming)
            .await
            .map_err(|_| SessionError::TimedOut("incoming connection"))?
            .map_err(SessionError::Incoming)?;
        self.transport.observe(&connection);
        let result = async {
            self.handshake_connection(&connection).await?;
            let (screen_writer, _) = self.transport.open_framed_bi(&connection).await?;
            let screen_task = tokio::spawn(screen_writer_task(
                screen_writer,
                pane.screen_rx,
                pane.pane_id.clone(),
                pane.host_peer_id.clone(),
                false,
            ));
            let (control_writer, control_reader) =
                match self.transport.open_framed_bi(&connection).await {
                    Ok(streams) => streams,
                    Err(error) => {
                        screen_task.abort();
                        return Err(error.into());
                    }
                };
            let lease_task = tokio::spawn(lease_writer_task(
                self.transport.endpoint_id().as_bytes().to_vec(),
                pane.lease_rx,
                pane.pane_id.clone(),
                control_writer,
            ));
            let control_task = tokio::spawn(control_reader_task(
                control_reader,
                connection.remote_id().as_bytes().to_vec(),
                pane.pane_id,
                pane.control_tx,
                None,
            ));
            let mut screen_task = screen_task;
            let mut lease_task = lease_task;
            let mut control_task = control_task;
            let result = tokio::select! {
                result = &mut screen_task => join_peer_task(result),
                result = &mut lease_task => join_peer_task(result),
                result = &mut control_task => join_peer_task(result),
            };
            screen_task.abort();
            lease_task.abort();
            control_task.abort();
            result
        }
        .await;
        if result.is_err() {
            connection.close(0u8.into(), b"");
        }
        result
    }

    async fn handshake_connection(
        &self,
        connection: &Connection,
    ) -> Result<JoinReceipt, SessionError> {
        let (mut send, mut recv) = self.transport.accept_bi(connection).await?;
        let envelope = self.transport.read_frame(&mut recv).await?;
        self.handshake_join(connection, &mut send, envelope).await
    }

    async fn handshake_join(
        &self,
        connection: &Connection,
        send: &mut SendStream,
        envelope: Envelope,
    ) -> Result<JoinReceipt, SessionError> {
        let remote_id = connection.remote_id();
        let join = match envelope.body {
            Some(envelope::Body::Join(join)) => join,
            _ => return Err(SessionError::InvalidJoin),
        };
        if join.session_id.as_slice() != self.ticket.session_id()
            || envelope.sender_peer_id.as_slice() != remote_id.as_bytes()
            || join.peer_id.as_slice() != remote_id.as_bytes()
        {
            return Err(SessionError::UnauthenticatedPeer);
        }
        let endpoint_addr: EndpointAddr = serde_json::from_slice(&join.endpoint_addr)
            .map_err(|_| SessionError::InvalidJoinEndpointAddress)?;
        if endpoint_addr.is_empty()
            || endpoint_addr.id.as_bytes() != remote_id.as_bytes()
            || endpoint_addr.id.as_bytes() != join.peer_id.as_slice()
            || endpoint_addr.id.as_bytes() != envelope.sender_peer_id.as_slice()
        {
            return Err(SessionError::InvalidJoinEndpointAddress);
        }

        let coordinator = self.transport.endpoint_id();
        let receipt = JoinReceipt {
            session_id: self.ticket.session_id().to_vec(),
            admitted_peer_id: remote_id.as_bytes().to_vec(),
            coordinator_peer_id: coordinator.as_bytes().to_vec(),
            endpoint_addr,
            display_name: join.display_name.clone(),
            identity: claimed_identity(&join),
            session_name: self.session_name.clone(),
            coordinator_epoch: self.coordinator_epoch,
            // Asked of this machine's own pairing record, which is the only
            // thing that can answer it and never leaves this box.
            enrolled: crate::pairing::load_or_empty().enrolment_admits(&join.enrol_secret),
        };
        self.transport
            .write_frame(
                send,
                &Envelope {
                    version: PROTOCOL_VERSION,
                    sender_peer_id: coordinator.as_bytes().to_vec(),
                    body: Some(envelope::Body::Welcome(Welcome {
                        session_id: receipt.session_id.clone(),
                        admitted_peer_id: receipt.admitted_peer_id.clone(),
                        coordinator_peer_id: receipt.coordinator_peer_id.clone(),
                        session_name: receipt.session_name.clone(),
                        coordinator_epoch: receipt.coordinator_epoch,
                    })),
                },
            )
            .await?;
        Ok(receipt)
    }

    /// Stands in for the request id a handshake refusal has no real request to name.
    /// Any non-zero value works; the protocol validator rejects zero.
    const JOIN_REFUSAL_REQUEST_ID: u64 = 1;

    /// Tell a joiner why it is being turned away, before dropping its connection.
    ///
    /// Uses the existing `LayoutReject` body rather than a new message, so no wire format
    /// changes. Without this the peer only observes a closed connection and can report
    /// nothing more useful than "connection lost".
    async fn refuse_join(
        &self,
        send: &mut SendStream,
        reason: LayoutRejectReason,
    ) -> Result<(), SessionError> {
        self.transport
            .write_frame(
                send,
                &Envelope {
                    version: PROTOCOL_VERSION,
                    sender_peer_id: self.transport.endpoint_id().as_bytes().to_vec(),
                    body: Some(envelope::Body::LayoutReject(LayoutReject {
                        // The handshake has no request to refer to, but the protocol
                        // validator rejects a zero request_id, so use a fixed sentinel.
                        request_id: Self::JOIN_REFUSAL_REQUEST_ID,
                        reason: reason as i32,
                    })),
                },
            )
            .await?;
        Ok(())
    }

    /// Let a refusal actually reach the peer before the connection is torn down.
    ///
    /// `finish()` only marks a stream complete; it does not wait for the bytes to leave.
    /// The caller closes the connection as soon as the refusal returns an error, and a
    /// QUIC close is immediate, so on a low-latency path the reject frame usually escapes
    /// first and on a real internet path it usually does not. The joiner then reports
    /// "connection lost" and the operator cannot tell a refusal from a crashed host.
    ///
    /// Waiting for the joiner to hang up gives the frame its flush. Bounded, because a
    /// peer that never closes must not hold an accept task open.
    async fn drain_refusal(&self, connection: &Connection) {
        let _ = timeout(HANDSHAKE_TIMEOUT, connection.closed()).await;
    }
}

/// A coordinator that keeps the shared layout authoritative while each admitted member has one
/// independent, long-lived control stream. Pane data streams deliberately remain outside this
/// type so they can later connect directly to their pane hosts.
#[derive(Clone)]
pub struct SharedLayoutHost {
    host: HostSession,
    pane_server: PaneServer,
    coordinator: Arc<Mutex<LayoutCoordinator>>,
    peers: Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    reservation_timeout: Duration,
    /// The coordinator signs its own requests like anybody else. Exempting it would leave
    /// exactly one identity in the session whose entries nobody could check.
    signer: IntentSigner,
    /// Invitations from members, waiting for the runtime to decide about them.
    ///
    /// A queue rather than a channel because the peer tasks are spawned one per
    /// member and the runtime is one loop that drains everything it owns; this
    /// is the same shape as `peers` and is drained the same way.
    fleet_invites: FleetInviteQueue,
    /// Rejections this coordinator produced for requests it made itself,
    /// waiting for its own runtime to pick them up. See [`push_own_reject`].
    own_rejects: OwnRejectQueue,
    /// Machines turned away for the p2pmux they run, for the runtime to mention.
    refused_versions: Arc<Mutex<RefusedVersions>>,
}

/// Peers refused because they speak another protocol version, each mentioned once.
#[derive(Default)]
struct RefusedVersions {
    /// A machine that is refused dials again and again.
    seen: BTreeSet<EndpointId>,
    unread: Vec<u32>,
}

/// What a host says as it closes the connection of a peer on another protocol version.
///
/// A close reason rather than a frame: a frame carries the version that makes it unreadable.
const PROTOCOL_CLOSE_REASON: &str = "p2pmux protocol ";

/// What the host's close says about a join that failed, when it says more than the failure.
///
/// Issue #174: a host on another protocol version closes the connection, and that read as a
/// host that could not be reached. One that never learned to give a reason still proves, by
/// closing, that it was reached.
fn hung_up(connection: &Connection) -> Option<SessionError> {
    let Some(ConnectionError::ApplicationClosed(close)) = connection.close_reason() else {
        return None;
    };
    if close.error_code != VarInt::from_u32(0) {
        return None;
    }
    let reason = std::str::from_utf8(&close.reason).ok()?;
    if let Some(theirs) = reason.strip_prefix(PROTOCOL_CLOSE_REASON) {
        return Some(SessionError::Transport(TransportError::Protocol(
            ProtocolError::UnsupportedVersion(theirs.parse().ok()?),
        )));
    }
    reason.is_empty().then_some(SessionError::HungUp)
}

/// Invitations received but not yet decided about. See
/// [`crate::protocol::FleetInvite`].
type FleetInviteQueue = Arc<Mutex<Vec<(Vec<u8>, String)>>>;

/// Rejections the coordinator produced for its own request. See
/// [`push_own_reject`].
type OwnRejectQueue = Arc<Mutex<Vec<LayoutReject>>>;

/// Record a rejection addressed to the coordinator itself.
///
/// Every other rejection is written to a control stream, and the coordinator
/// has no control stream to itself: `peers` holds the machines that connected
/// *to* this one, so `send_to_peer` handed its own peer id to a map that could
/// never contain it and dropped the frame without a word.
///
/// That silence is the whole bug. Ask for a terminal on a machine that refuses
/// it, from the machine that started the session — the overwhelmingly common
/// shape, since the machine you are sitting at is usually the one that opened
/// the room — and the screen left Home, opened nothing, and said nothing, for
/// ever. Every sentence written for that moment was addressed to a peer that
/// does not exist.
///
/// Bounded like the invite queue and for the same reason, and dropping the
/// newest for the same reason too: the queued ones are older answers to
/// requests that are still waiting for them.
fn deliver_reject(
    peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    own_peer_id: &[u8],
    own_rejects: &OwnRejectQueue,
    targeted: TargetedLayoutReject,
) {
    if targeted.peer_id == own_peer_id {
        push_own_reject(own_rejects, targeted.reject);
        return;
    }
    send_to_peer(
        peers,
        &targeted.peer_id,
        coordinator_envelope(own_peer_id, envelope::Body::LayoutReject(targeted.reject)),
    );
}

fn push_own_reject(queue: &OwnRejectQueue, reject: LayoutReject) {
    const MAX_QUEUED_REJECTS: usize = 16;
    if let Ok(mut queue) = queue.lock()
        && queue.len() < MAX_QUEUED_REJECTS
    {
        queue.push(reject);
    }
}

/// Record an invitation for the runtime to pick up.
///
/// Bounded, because a peer that is misbehaving must not be able to grow this
/// without limit while nobody is draining it. Dropping the newest is right:
/// the ones already queued are older invitations that are still just as valid.
fn push_fleet_invite(queue: &FleetInviteQueue, from_peer_id: Vec<u8>, ticket: String) {
    const MAX_QUEUED_INVITES: usize = 16;
    if let Ok(mut queue) = queue.lock()
        && queue.len() < MAX_QUEUED_INVITES
    {
        queue.push((from_peer_id, ticket));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LayoutControlEvent {
    Snapshot(SessionSnapshot),
    AgentRoster(AgentRoster),
    Presence(PresenceRoster),
    Reservation(PaneReservation),
    Commit(LayoutCommit),
    Reject(LayoutReject),
    /// A machine in this session says it has started another one.
    ///
    /// Whether to go is decided by the receiver, against its own pairing
    /// record. See [`crate::protocol::FleetInvite`].
    FleetInvite {
        from_peer_id: Vec<u8>,
        ticket: String,
    },
    Disconnected,
    /// The coordinator said it is leaving, rather than going quiet.
    CoordinatorLeft,
}

/// Applies authoritative control-plane layout state to a member's local pane registry before the
/// runtime attempts direct subscriptions described by that state.
#[derive(Clone)]
pub struct PaneLayoutReconciler {
    panes: PaneServer,
}

impl PaneLayoutReconciler {
    pub fn new(panes: PaneServer) -> Self {
        Self { panes }
    }

    pub fn apply(&self, event: &LayoutControlEvent) -> Result<(), SessionError> {
        let state = match event {
            LayoutControlEvent::Snapshot(snapshot) => snapshot.state.as_ref(),
            LayoutControlEvent::Commit(commit) => commit.state.as_ref(),
            LayoutControlEvent::AgentRoster(_)
            | LayoutControlEvent::FleetInvite { .. }
            | LayoutControlEvent::Presence(_)
            | LayoutControlEvent::Reservation(_)
            | LayoutControlEvent::Reject(_)
            | LayoutControlEvent::Disconnected
            | LayoutControlEvent::CoordinatorLeft => None,
        };
        match state {
            Some(state) => self.panes.replace_roster_from_layout(state),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum LayoutControlQueueError {
    Full,
    Closed,
}

enum LayoutClientMessage {
    /// Boxed because a signed request dwarfs every other message in this queue, and an
    /// unboxed variant would make each of them pay for it.
    Request(Box<LayoutRequest>),
    Ready(PaneReady),
    Failed(PaneFailed),
    AgentRoster(AgentRoster),
    Presence(Presence),
    FleetInvite(crate::protocol::FleetInvite),
    /// This member has learnt what it is. See `protocol::DeclareKind`.
    DeclareKind(crate::protocol::DeclareKind),
}

const TARGETED_CONTROL_QUEUE_CAPACITY: usize = 16;

/// Outbound layout commits held per peer while its writer catches up.
///
/// Deeper than the targeted queue because these arrive in bursts: a storm of structural
/// edits from several members seals one commit each, back to back, and every one of them
/// has to reach every peer. Overflowing costs the peer its session (see
/// `broadcast_commit`), so the queue is sized to make that a genuine stall rather than
/// ordinary burst traffic.
const COMMIT_CONTROL_QUEUE_CAPACITY: usize = 256;

/// Latest-wins outbound classes, in the order their slots appear in `pending_watch`.
/// Each is its own watch channel so a newer message of one class never discards a
/// pending message of another.
const WATCH_STATE: usize = 0;
const WATCH_ROSTER: usize = 1;
const WATCH_PRESENCE: usize = 2;
const WATCH_CLASSES: usize = 3;

/// Outbound classes that are queued rather than superseded: every message has to arrive,
/// in the order it was published. Sequences are unique per peer, so two of these never
/// tie with each other and the order below is only a tie-break against the watch classes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OrderedLane {
    Targeted,
    Commit,
}

#[derive(Clone)]
struct ControlMailbox {
    initial_tx: mpsc::Sender<Envelope>,
    state_tx: watch::Sender<Option<SequencedEnvelope>>,
    roster_tx: watch::Sender<Option<SequencedEnvelope>>,
    presence_tx: watch::Sender<Option<SequencedEnvelope>>,
    targeted_tx: mpsc::Sender<SequencedEnvelope>,
    commit_tx: mpsc::Sender<SequencedEnvelope>,
    next_sequence: Arc<AtomicU64>,
}

struct ControlMailboxReceivers {
    initial_rx: mpsc::Receiver<Envelope>,
    state_rx: watch::Receiver<Option<SequencedEnvelope>>,
    roster_rx: watch::Receiver<Option<SequencedEnvelope>>,
    presence_rx: watch::Receiver<Option<SequencedEnvelope>>,
    targeted_rx: mpsc::Receiver<SequencedEnvelope>,
    commit_rx: mpsc::Receiver<SequencedEnvelope>,
}

#[derive(Clone)]
struct SequencedEnvelope {
    sequence: u64,
    envelope: Envelope,
}

impl ControlMailbox {
    fn new() -> (Self, ControlMailboxReceivers) {
        let (initial_tx, initial_rx) = mpsc::channel(33);
        let (state_tx, state_rx) = watch::channel(None);
        let (roster_tx, roster_rx) = watch::channel(None);
        let (presence_tx, presence_rx) = watch::channel(None);
        let (targeted_tx, targeted_rx) = mpsc::channel(TARGETED_CONTROL_QUEUE_CAPACITY);
        let (commit_tx, commit_rx) = mpsc::channel(COMMIT_CONTROL_QUEUE_CAPACITY);
        (
            Self {
                initial_tx,
                state_tx,
                roster_tx,
                presence_tx,
                targeted_tx,
                commit_tx,
                next_sequence: Arc::new(AtomicU64::new(1)),
            },
            ControlMailboxReceivers {
                initial_rx,
                state_rx,
                roster_rx,
                presence_rx,
                targeted_rx,
                commit_rx,
            },
        )
    }

    fn enqueue_initial(&self, envelope: Envelope) -> bool {
        self.initial_tx.try_send(envelope).is_ok()
    }

    fn publish_state(&self, envelope: Envelope) {
        self.state_tx.send_replace(Some(self.sequenced(envelope)));
    }

    fn publish_roster(&self, envelope: Envelope) {
        self.roster_tx.send_replace(Some(self.sequenced(envelope)));
    }

    fn publish_presence(&self, envelope: Envelope) {
        self.presence_tx
            .send_replace(Some(self.sequenced(envelope)));
    }

    fn enqueue_targeted(&self, envelope: Envelope) -> bool {
        self.targeted_tx.try_send(self.sequenced(envelope)).is_ok()
    }

    /// Queue one layout commit. Never coalesces, unlike `publish_state`.
    ///
    /// A commit is a link in a signed chain, so the peer needs every one of them in
    /// order: drop a link and the next commit fails `prev_hash`, which the member reads
    /// as an unverifiable chain and answers by leaving the session. Latest-wins delivery
    /// is right for a revisioned snapshot and wrong for a chain.
    fn enqueue_commit(&self, envelope: Envelope) -> bool {
        self.commit_tx.try_send(self.sequenced(envelope)).is_ok()
    }

    fn sequenced(&self, envelope: Envelope) -> SequencedEnvelope {
        SequencedEnvelope {
            sequence: self.next_sequence.fetch_add(1, Ordering::SeqCst),
            envelope,
        }
    }
}

struct ControlPeer {
    mailbox: ControlMailbox,
    reader_abort: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    connection: Option<Connection>,
}

impl ControlPeer {
    #[cfg(test)]
    fn new(
        mailbox: ControlMailbox,
        reader_abort: tokio::task::AbortHandle,
        connection: Option<Connection>,
    ) -> Self {
        Self {
            mailbox,
            reader_abort: Arc::new(Mutex::new(Some(reader_abort))),
            connection,
        }
    }

    fn pending_reader(mailbox: ControlMailbox, connection: Connection) -> Self {
        Self {
            mailbox,
            reader_abort: Arc::new(Mutex::new(None)),
            connection: Some(connection),
        }
    }

    fn shutdown(self) {
        if let Ok(mut slot) = self.reader_abort.lock()
            && let Some(reader_abort) = slot.take()
        {
            reader_abort.abort();
        }
        if let Some(connection) = self.connection {
            connection.close(0u8.into(), b"");
        }
    }
}

trait ControlFrameSink: Send {
    fn write_control<'a>(
        &'a mut self,
        envelope: &'a Envelope,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

impl ControlFrameSink for crate::transport::FrameWriter {
    fn write_control<'a>(
        &'a mut self,
        envelope: &'a Envelope,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { self.write_next(envelope).await.is_ok() })
    }
}

/// The member side of a shared-layout control connection.
pub struct SharedLayoutMember {
    pub peer_id: Vec<u8>,
    pub coordinator_peer_id: Vec<u8>,
    /// The epoch this member is following, which is what a promotion has to move past.
    pub coordinator_epoch: u64,
    /// Shared with the reader task, so a promoted member can read the chain head it verified.
    verifier: Arc<Mutex<LedgerVerifier>>,
    pub session_name: String,
    pub events: mpsc::Receiver<LayoutControlEvent>,
    signer: IntentSigner,
    outbound: mpsc::Sender<LayoutClientMessage>,
    transport: Transport,
    connection: Connection,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl SharedLayoutMember {
    /// Creates the member-side direct pane service; callers supply the session ID from their
    /// authenticated join ticket and keep its roster synchronized with layout commits.
    pub fn pane_server(&self, session_id: Vec<u8>) -> Result<PaneServer, SessionError> {
        PaneServer::new(self.transport.clone(), session_id)
    }

    /// The endpoint that owns this member's locally hosted panes and outbound subscriptions.
    pub fn transport(&self) -> Transport {
        self.transport.clone()
    }

    /// Where in the ledger this member had got to, for a successor resuming the chain.
    ///
    /// A member that dropped early holds an earlier head than one that kept up. That is
    /// fine: whichever of them is promoted, everyone re-anchors on the first entry the new
    /// epoch produces, so the chain stays checkable from that point on without needing the
    /// room to have agreed on where it was when the coordinator vanished.
    pub fn ledger_head(&self) -> (u64, [u8; crate::protocol::LEDGER_HASH_BYTES]) {
        self.verifier
            .lock()
            .map(|verifier| verifier.head())
            .unwrap_or((1, crate::ledger::GENESIS_PREV_HASH))
    }

    pub fn try_request(&self, request: LayoutRequest) -> Result<(), LayoutControlQueueError> {
        self.outbound
            .try_send(LayoutClientMessage::Request(Box::new(sign_request(
                &self.signer,
                request,
            ))))
            .map_err(layout_queue_error)
    }

    pub fn try_ready(&self, ready: PaneReady) -> Result<(), LayoutControlQueueError> {
        self.outbound
            .try_send(LayoutClientMessage::Ready(sign_ready(&self.signer, ready)))
            .map_err(layout_queue_error)
    }

    pub fn try_failed(&self, failed: PaneFailed) -> Result<(), LayoutControlQueueError> {
        self.outbound
            .try_send(LayoutClientMessage::Failed(failed))
            .map_err(layout_queue_error)
    }

    /// Publish this member's full hosted-agent replacement to the coordinator.
    pub fn try_agent_roster(&self, roster: AgentRoster) -> Result<(), LayoutControlQueueError> {
        self.outbound
            .try_send(LayoutClientMessage::AgentRoster(roster))
            .map_err(layout_queue_error)
    }

    /// Offer a session this machine started to the rest of the fleet.
    ///
    /// `from_peer_id` is left empty: the coordinator overwrites it with the
    /// peer it authenticated, which is the only value a member receiving the
    /// relay could act on safely.
    pub fn try_fleet_invite(&self, ticket: String) -> Result<(), LayoutControlQueueError> {
        self.outbound
            .try_send(LayoutClientMessage::FleetInvite(
                crate::protocol::FleetInvite {
                    ticket,
                    from_peer_id: Vec::new(),
                },
            ))
            .map_err(layout_queue_error)
    }

    /// Tell the coordinator this member has joined a fleet since it announced
    /// itself. See [`crate::protocol::DeclareKind`].
    pub fn try_declare_kind(
        &self,
        kind: crate::layout::MemberKind,
    ) -> Result<(), LayoutControlQueueError> {
        self.outbound
            .try_send(LayoutClientMessage::DeclareKind(
                crate::protocol::DeclareKind {
                    kind: wire_member_kind(kind) as i32,
                },
            ))
            .map_err(layout_queue_error)
    }

    /// Publish where this member is now looking to the coordinator.
    pub fn try_presence(&self, presence: Presence) -> Result<(), LayoutControlQueueError> {
        self.outbound
            .try_send(LayoutClientMessage::Presence(presence))
            .map_err(layout_queue_error)
    }

    /// Closes only the persistent coordinator-control connection. Direct pane subscriptions use
    /// separate connections and must be revoked by the coordinator's authoritative roster update.
    pub fn disconnect_control(&self) {
        self.connection.close(0u8.into(), b"control disconnected");
    }

    pub async fn shutdown(mut self) {
        for task in &self.tasks {
            task.abort();
        }
        while let Some(task) = self.tasks.pop() {
            let _ = task.await;
        }
        self.connection.close(0u8.into(), b"");
        self.transport.close().await;
    }
}

impl Drop for SharedLayoutMember {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.connection.close(0u8.into(), b"");
    }
}

impl SharedLayoutHost {
    pub fn new(host: HostSession, grid_rows: u16, grid_cols: u16) -> Result<Self, SessionError> {
        Self::with_display_name(host, String::new(), grid_rows, grid_cols)
    }

    pub fn with_display_name(
        host: HostSession,
        display_name: String,
        grid_rows: u16,
        grid_cols: u16,
    ) -> Result<Self, SessionError> {
        Self::with_reservation_timeout_and_display_name(
            host,
            display_name,
            grid_rows,
            grid_cols,
            DEFAULT_RESERVATION_TIMEOUT,
        )
    }

    pub fn with_reservation_timeout(
        host: HostSession,
        grid_rows: u16,
        grid_cols: u16,
        reservation_timeout: Duration,
    ) -> Result<Self, SessionError> {
        Self::with_reservation_timeout_and_display_name(
            host,
            String::new(),
            grid_rows,
            grid_cols,
            reservation_timeout,
        )
    }

    pub fn with_reservation_timeout_and_display_name(
        host: HostSession,
        display_name: String,
        grid_rows: u16,
        grid_cols: u16,
        reservation_timeout: Duration,
    ) -> Result<Self, SessionError> {
        let pane_server = host.pane_server();
        let coordinator_peer_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        // The ledger is signed with the same endpoint key the joiners already authenticated
        // through the ticket, so no separate trust root has to be established for it.
        let ledger = LedgerWriter::new(
            host.ticket().session_id().to_vec(),
            host.transport.secret_key(),
        );
        let mut coordinator = LayoutCoordinator::with_reservation_timeout_and_display_name(
            coordinator_peer_id,
            host.ticket().endpoint_addr().clone(),
            ledger,
            display_name,
            grid_rows,
            grid_cols,
            reservation_timeout,
            Instant::now(),
        )?;
        coordinator.set_session_name(host.session_name());
        let signer = IntentSigner::new(
            host.ticket().session_id().to_vec(),
            host.transport.secret_key(),
        );
        Ok(Self {
            host,
            pane_server,
            fleet_invites: FleetInviteQueue::default(),
            own_rejects: OwnRejectQueue::default(),
            refused_versions: Arc::default(),
            coordinator: Arc::new(Mutex::new(coordinator)),
            peers: Arc::new(Mutex::new(BTreeMap::new())),
            reservation_timeout,
            signer,
        })
    }

    /// Take over a session that already exists, keeping the pane service already serving it.
    ///
    /// The pane server is passed in rather than built, and that is the whole point: the
    /// promoted member is already hosting PTYs and already serving subscriptions to them. A
    /// fresh one would be an empty registry, and every pane this machine runs would vanish
    /// from the session at the instant it took charge of it.
    ///
    /// The ledger resumes at `ledger_head` under `epoch`, so the entries this coordinator
    /// seals extend the history the room already holds instead of forking one beside it.
    pub fn take_over(
        host: HostSession,
        pane_server: PaneServer,
        snapshot: LayoutSnapshot,
        ledger_head: (u64, [u8; crate::protocol::LEDGER_HASH_BYTES]),
        reservation_timeout: Duration,
    ) -> Result<Self, SessionError> {
        let coordinator_peer_id = host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let session_id = host.ticket().session_id().to_vec();
        let (next_seq, prev_hash) = ledger_head;
        let ledger = LedgerWriter::resume(
            session_id.clone(),
            host.transport.secret_key(),
            next_seq,
            prev_hash,
            host.coordinator_epoch(),
        );
        let mut coordinator =
            LayoutCoordinator::restore(coordinator_peer_id, snapshot, ledger, reservation_timeout)?;
        coordinator.set_session_name(host.session_name());
        let signer = IntentSigner::new(session_id, host.transport.secret_key());
        Ok(Self {
            host,
            pane_server,
            fleet_invites: FleetInviteQueue::default(),
            own_rejects: OwnRejectQueue::default(),
            refused_versions: Arc::default(),
            coordinator: Arc::new(Mutex::new(coordinator)),
            peers: Arc::new(Mutex::new(BTreeMap::new())),
            reservation_timeout,
            signer,
        })
    }

    /// Announce this takeover into the ledger, so it is part of the record like any change.
    ///
    /// Authored on the successor's own account: the coordinator it replaces is not there to
    /// author anything, which is the situation this whole path exists for. What makes the
    /// entry believable is not its contents but that every member reached the same
    /// conclusion independently before accepting the key that signs it.
    pub fn announce_takeover(
        &self,
        replaced_peer_id: Vec<u8>,
    ) -> Result<LayoutCommit, SessionError> {
        let record = CoordinatorChangeRecord {
            coordinator_peer_id: self.host.ticket().endpoint_addr().id.as_bytes().to_vec(),
            endpoint_addr: serde_json::to_vec(self.host.ticket().endpoint_addr())
                .map_err(|_| SessionError::InvalidPostWelcome)?,
            epoch: self.host.coordinator_epoch(),
            replaced_peer_id,
        };
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?;
        let commit = coordinator.seal_coordinator_change(&record)?;
        broadcast_envelope(
            &self.peers,
            coordinator_envelope(
                self.host.ticket().endpoint_addr().id.as_bytes(),
                envelope::Body::LayoutCommit(commit.clone()),
            ),
        );
        Ok(commit)
    }

    pub fn ticket(&self) -> &JoinTicket {
        self.host.ticket()
    }

    /// Adopt an address refresh that this host already committed to the
    /// coordinator state from its asynchronous discovery task.
    pub fn set_ticket(&mut self, ticket: JoinTicket) {
        self.host.ticket = ticket;
    }

    /// Refresh the initial invitation after discovery without making clients
    /// wait for it. The coordinator's own member entry changes with the ticket
    /// so a later snapshot never advertises the stale endpoint.
    pub async fn refresh_ticket_after_online(
        &mut self,
    ) -> Result<Option<JoinTicket>, SessionError> {
        let Some(ticket) = self.host.refresh_ticket_after_online().await? else {
            return Ok(None);
        };
        let peer_id = ticket.endpoint_addr().id.as_bytes().to_vec();
        // The address is discovered on this task while a pane reservation is
        // held on another, across the pty spawn. Committing here cancels that
        // reservation, and the spawn comes back as "did not answer". The
        // address can wait; the reservation cannot. Checked and committed
        // under the same lock so a reservation that starts between the two
        // cannot be cancelled either.
        let deadline = Instant::now() + DEFAULT_RESERVATION_TIMEOUT;
        let change = loop {
            // The guard must not be live across the sleep: this future is spawned.
            let outcome = {
                let mut coordinator = self
                    .coordinator
                    .lock()
                    .map_err(|_| SessionError::PeerTask)?;
                if coordinator.reservation_in_flight() && Instant::now() < deadline {
                    None
                } else {
                    Some(
                        coordinator
                            .update_member_endpoint(&peer_id, ticket.endpoint_addr().clone())?,
                    )
                }
            };
            let Some(change) = outcome else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            break change;
        };
        broadcast_envelope(
            &self.peers,
            coordinator_envelope(&peer_id, envelope::Body::LayoutCommit(change.commit)),
        );
        if let Some(reject) = change.invalidated_reservation {
            deliver_reject(&self.peers, &peer_id, &self.own_rejects, reject);
        }
        Ok(Some(ticket))
    }

    /// How many takeovers this session has been through, this one included.
    pub fn coordinator_epoch(&self) -> u64 {
        self.host.coordinator_epoch()
    }

    /// How many members currently hold a control stream to this coordinator.
    ///
    /// Zero in a session that has other members in it is the coordinator's own version of
    /// losing the coordinator: from here there is no way to tell "everyone left" from "my
    /// network dropped", and the second one means the room is off electing a successor.
    pub fn connected_peers(&self) -> usize {
        self.peers.lock().map(|peers| peers.len()).unwrap_or(0)
    }

    /// Whether the layout lists somebody who is neither attached here nor known to be away.
    pub fn has_unaccounted_members(&self) -> bool {
        let me = self.host.ticket().endpoint_addr().id.as_bytes();
        let (Ok(coordinator), Ok(peers)) = (self.coordinator.lock(), self.peers.lock()) else {
            return false;
        };
        coordinator.state.members().iter().any(|member| {
            member.peer_id != me
                && !peers.contains_key(&member.peer_id)
                && !coordinator.is_away(&member.peer_id)
        })
    }

    /// Whether this member's link died and its place is being kept.
    pub fn is_away(&self, peer_id: &[u8]) -> bool {
        self.coordinator
            .lock()
            .is_ok_and(|coordinator| coordinator.is_away(peer_id))
    }

    /// Drop every member's control stream, on the way to giving the role up.
    ///
    /// Called by a coordinator that was isolated long enough for the room to elect somebody
    /// else. Any peer still attached here is following a coordinator that no longer is one,
    /// and leaving those streams open would let it keep sealing entries onto a ledger the
    /// session has already moved past.
    pub fn disconnect_peers(&self) {
        if let Ok(mut coordinator) = self.coordinator.lock() {
            coordinator.away.clear();
        }
        let peers = match self.peers.lock() {
            Ok(mut peers) => std::mem::take(&mut *peers),
            Err(_) => return,
        };
        for (_, peer) in peers {
            peer.shutdown();
        }
    }

    /// Tell every member this coordinator is going away on purpose.
    pub fn announce_departure(&self) {
        let peers = match self.peers.lock() {
            Ok(mut peers) => std::mem::take(&mut *peers),
            Err(_) => return,
        };
        for peer in peers.into_values() {
            if let Some(connection) = &peer.connection {
                connection.close(COORDINATOR_LEFT, b"coordinator left");
            }
            peer.shutdown();
        }
    }

    /// Take a member that left, and the panes that went with it, out of the layout.
    pub fn remove_departed(&self, peer_id: &[u8]) {
        disconnect_or_remove(
            &self.peers,
            Some(&self.departure(None)),
            peer_id,
            Ended::Left,
        );
    }

    /// What ending one member's control stream needs. `connection` is the stream's own, when
    /// there is one, so that a late ending is not taken for the end of a newer one.
    fn departure(&self, connection: Option<Connection>) -> CoordinatorDeparture {
        CoordinatorDeparture {
            coordinator: Arc::clone(&self.coordinator),
            coordinator_peer_id: self.host.ticket().endpoint_addr().id.as_bytes().to_vec(),
            pane_server: self.pane_server.clone(),
            connection,
        }
    }

    pub fn address_ready(&self) -> bool {
        self.host.address_ready()
    }

    /// Cloned endpoint used for direct subscriptions to panes owned by other members.
    pub fn transport(&self) -> Transport {
        self.host.transport.clone()
    }

    /// Returns the coordinator's current full layout for its own local renderer.
    pub fn session_snapshot(&self) -> Result<SessionSnapshot, SessionError> {
        self.coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .session_snapshot()
            .map_err(|_| SessionError::InvalidPostWelcome)
    }

    /// Every host's cached roster, members' included.
    ///
    /// `broadcast_roster` sends an accepted roster to the *peers*, and the coordinator is
    /// not one of them — so without polling here, the one place a member's agents never
    /// appear is the coordinator's own overlay. Presence solves the same problem with
    /// [`Self::presence_if_newer`]; rosters carry a per-host generation already, so the
    /// caller filters on that instead of needing a second epoch.
    pub fn agent_rosters(&self) -> Result<Vec<AgentRoster>, SessionError> {
        Ok(self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .agent_rosters())
    }

    /// Publish the coordinator host's own full agent roster through the same relay path.
    pub fn publish_local_agent_roster(&self, roster: AgentRoster) -> Result<(), SessionError> {
        let peer_id = self.host.transport.endpoint_id().as_bytes().to_vec();
        let accepted = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .accept_agent_roster(&peer_id, roster);
        if let Some(roster) = accepted {
            broadcast_roster(
                &self.peers,
                coordinator_envelope(&peer_id, envelope::Body::AgentRoster(roster)),
            );
        }
        Ok(())
    }

    /// The full presence set, but only if it changed since the caller last saw it.
    ///
    /// The coordinator is the authority and never receives its own broadcasts, so this is
    /// how its renderer learns that a member moved. Returns the epoch to poll with next.
    pub fn presence_if_newer(&self, seen_epoch: u64) -> Option<(u64, PresenceRoster)> {
        let coordinator = self.coordinator.lock().ok()?;
        let epoch = coordinator.presence_epoch();
        (epoch > seen_epoch).then(|| (epoch, coordinator.presence_roster()))
    }

    /// Publish the coordinator host's own focus through the same relay path.
    ///
    /// Returns the resulting full roster so the coordinator's renderer can show itself in
    /// the same place its peers will, without a round trip.
    pub fn publish_local_presence(
        &self,
        presence: Presence,
    ) -> Result<Option<PresenceRoster>, SessionError> {
        let peer_id = self.host.transport.endpoint_id().as_bytes().to_vec();
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?;
        let Some(_) = coordinator.accept_presence(&peer_id, presence) else {
            return Ok(None);
        };
        // Still holding the coordinator: the roster's session name is whatever
        // the lock says now, not whatever it said when this focus arrived.
        let roster = coordinator.presence_roster();
        broadcast_presence(
            &self.peers,
            coordinator_envelope(&peer_id, envelope::Body::PresenceRoster(roster.clone())),
        );
        Ok(Some(roster))
    }

    /// The session is going by `name` now.
    ///
    /// Welcomes after this tell new joiners. Members already in the session
    /// hear it on the next presence roster, published before this lock is
    /// released so a focus update cannot overwrite it with the previous name.
    pub fn rename_session(&mut self, name: &str) {
        let host_changed = self.host.session_name() != name;
        self.host.set_session_name(name);
        let Ok(mut coordinator) = self.coordinator.lock() else {
            return;
        };
        let coordinator_changed = coordinator.session_name() != name;
        coordinator.set_session_name(name);
        if !host_changed && !coordinator_changed {
            return;
        }
        let roster = coordinator.presence_roster();
        let peer_id = self.host.ticket().endpoint_addr().id.as_bytes().to_vec();
        broadcast_presence(
            &self.peers,
            coordinator_envelope(&peer_id, envelope::Body::PresenceRoster(roster)),
        );
    }

    /// Applies a request made by the coordinator process itself. Remote peers receive the same
    /// commit as they would for a member-originated request; the caller applies the returned
    /// response to its own renderer.
    pub fn handle_local_request(
        &self,
        request: LayoutRequest,
    ) -> Result<CoordinatorResponse, SessionError> {
        let request = sign_request(&self.signer, request);
        let peer_id = self.host.transport.endpoint_id().as_bytes().to_vec();
        let response = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .handle_request(&peer_id, request);
        self.publish_local_response(&response)?;
        Ok(response)
    }

    /// Commits a coordinator-local reservation only after its PTY has been registered.
    pub fn handle_local_ready(
        &self,
        ready: PaneReady,
    ) -> Result<CoordinatorResponse, SessionError> {
        let ready = sign_ready(&self.signer, ready);
        let peer_id = self.host.transport.endpoint_id().as_bytes().to_vec();
        let response = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .handle_pane_ready(&peer_id, ready);
        self.publish_local_response(&response)?;
        Ok(response)
    }

    /// Cancels a failed coordinator-local spawn and makes the corresponding rejection available
    /// to the local runtime without advertising an unready pane.
    pub fn handle_local_failed(&self, failed: PaneFailed) -> Result<LayoutReject, SessionError> {
        let peer_id = self.host.transport.endpoint_id().as_bytes().to_vec();
        let rejection = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .handle_pane_failed(&peer_id, failed)
            .reject;
        Ok(rejection)
    }

    fn publish_local_response(&self, response: &CoordinatorResponse) -> Result<(), SessionError> {
        match response {
            CoordinatorResponse::Commit(commit) => {
                let state = commit
                    .state
                    .as_ref()
                    .ok_or(SessionError::InvalidPostWelcome)?;
                self.pane_server.replace_roster_from_layout(state)?;
                self.broadcast_commit(commit.clone());
            }
            // The coordinator asked for a terminal on somebody else's machine.
            // Its own runtime must not act on the reservation — see
            // [`Self::reservation_is_local`] — so the peer that has to is sent
            // it here, over the same control stream a member request uses.
            CoordinatorResponse::Reservation(reservation)
                if !self.reservation_is_local(reservation) =>
            {
                send_to_peer(
                    &self.peers,
                    &reservation.host_peer_id,
                    coordinator_envelope(
                        self.host.transport.endpoint_id().as_bytes(),
                        envelope::Body::PaneReservation(reservation.clone()),
                    ),
                );
            }
            CoordinatorResponse::Reservation(_) | CoordinatorResponse::Reject(_) => {}
        }
        Ok(())
    }

    /// Whether a reservation is one this process has to fulfil itself.
    ///
    /// Empty means "the peer that asked", which on this path is always this
    /// one, so a request that named no machine stays exactly as it was.
    pub fn reservation_is_local(&self, reservation: &PaneReservation) -> bool {
        reservation.host_peer_id.is_empty()
            || reservation.host_peer_id == self.host.transport.endpoint_id().as_bytes()
    }

    /// Creates the coordinator-owned pane registry. The runtime must keep this registry's roster
    /// and local pane registrations synchronized from authoritative layout commits.
    pub fn pane_server(&self) -> PaneServer {
        self.pane_server.clone()
    }

    /// Creates the only incoming acceptor for an endpoint that serves both layout control and
    /// direct panes. Do not run `accept_one_member` or `PaneServer::accept_loop` beside it.
    /// Close or reopen the session to peers that have never been admitted.
    ///
    /// Only the coordinator can do this, because only the coordinator answers joins.
    /// Returns the resulting state so a caller can report it without a second lookup.
    /// Offer a session this machine started to every member.
    ///
    /// Stamped with this coordinator's own peer id, for the same reason the
    /// relay path stamps a member's: the receiver has to know whose invitation
    /// it is in order to ask its pairing record about it.
    pub fn announce_fleet_invite(&self, ticket: String) -> Result<usize, SessionError> {
        // Queued, never published as state. See [`enqueue_except`].
        Ok(enqueue_except(
            &self.peers,
            &[],
            coordinator_envelope(
                self.host.transport.endpoint_id().as_bytes(),
                envelope::Body::FleetInvite(crate::protocol::FleetInvite {
                    ticket,
                    from_peer_id: self.host.transport.endpoint_id().as_bytes().to_vec(),
                }),
            ),
        ))
    }

    /// Invitations members sent, for the runtime to decide about.
    pub fn take_fleet_invites(&self) -> Vec<(Vec<u8>, String)> {
        self.fleet_invites
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default()
    }

    /// Answers to this coordinator's own requests that a member refused. See
    /// [`push_own_reject`].
    pub fn take_own_rejects(&self) -> Vec<LayoutReject> {
        self.own_rejects
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default()
    }

    /// The protocol versions of machines turned away for theirs since this was last asked.
    pub fn take_refused_versions(&self) -> Vec<u32> {
        self.refused_versions
            .lock()
            .map(|mut refused| std::mem::take(&mut refused.unread))
            .unwrap_or_default()
    }

    fn note_refused_version(&self, peer: EndpointId, version: u32) {
        /// Anybody can dial, and each new name is remembered.
        const MOST: usize = 64;
        if let Ok(mut refused) = self.refused_versions.lock()
            && refused.seen.len() < MOST
            && refused.seen.insert(peer)
        {
            refused.unread.push(version);
            crate::io_wait::pulse();
        }
    }

    pub fn set_session_lock(&self, locked: bool) -> Result<bool, SessionError> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?;
        coordinator.set_locked(locked);
        Ok(coordinator.is_locked())
    }

    /// Record that this coordinator has joined a fleet since it opened the
    /// session, and tell the members so.
    ///
    /// The counterpart of a member's `DeclareKind`, for the machine that has no
    /// coordinator to send one to. Returns whether anything moved, so a caller
    /// on a timer can say this every tick and cost nothing when it is already
    /// true.
    pub fn declare_local_kind(&self, kind: LayoutMemberKind) -> Result<bool, SessionError> {
        let peer_id = self.host.ticket().endpoint_addr().id.as_bytes().to_vec();
        let change = self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .declare_member_kind(&peer_id, kind)
            .map_err(|_| SessionError::InvalidPostWelcome)?;
        let Some(change) = change else {
            return Ok(false);
        };
        if let Some(state) = change.commit.state.as_ref() {
            self.pane_server.replace_roster_from_layout(state)?;
        }
        self.broadcast_commit(change.commit);
        if let Some(reject) = change.invalidated_reservation {
            self.send_reject(reject);
        }
        Ok(true)
    }

    pub fn is_session_locked(&self) -> Result<bool, SessionError> {
        Ok(self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .is_locked())
    }

    /// Strike one endpoint key off the roster and put its member out of the session.
    ///
    /// Returns whether the roster changed, so a caller can stay quiet about a key that was
    /// already revoked. Revoking a key that is not currently connected is allowed and
    /// meaningful: it is how a host refuses a device before it ever knocks.
    ///
    /// Revoking the coordinator's own key is refused. It would leave a session whose only
    /// authority cannot rejoin it, and the coordinator is not a peer it can turn away.
    pub fn revoke_member(&self, peer_id: &[u8]) -> Result<bool, SessionError> {
        if peer_id == self.host.ticket().endpoint_addr().id.as_bytes() {
            return Ok(false);
        }
        let change = {
            let mut coordinator = self
                .coordinator
                .lock()
                .map_err(|_| SessionError::PeerTask)?;
            if !coordinator.revoke(peer_id.to_vec()) {
                return Ok(false);
            }
            // A revoked key that never joined has no member record to remove; the roster
            // entry alone is the whole effect.
            coordinator.remove_member(peer_id).ok()
        };
        // Drop the control connection before announcing the departure, so the evicted peer
        // cannot act on the very commit that removes it.
        remove_control_peer(&self.peers, peer_id);
        if let Some(change) = change {
            if let Some(state) = change.commit.state.as_ref() {
                self.pane_server.replace_roster_from_layout(state)?;
            }
            self.broadcast_commit(change.commit);
            if let Some(reject) = change.invalidated_reservation {
                self.send_reject(reject);
            }
        }
        Ok(true)
    }

    /// Every endpoint key this session has admitted or revoked, for display and audit.
    pub fn roster(&self) -> Result<Vec<(Vec<u8>, RosterStatus)>, SessionError> {
        Ok(self
            .coordinator
            .lock()
            .map_err(|_| SessionError::PeerTask)?
            .roster()
            .entries()
            .map(|(peer_id, status)| (peer_id.to_vec(), status))
            .collect())
    }

    pub fn incoming_dispatcher(
        &self,
        panes: PaneServer,
    ) -> Result<IncomingDispatcher, SessionError> {
        IncomingDispatcher::new(self.clone(), panes)
    }

    /// Accept one authenticated member and then its persistent control stream.
    pub async fn accept_one_member(&self) -> Result<JoinReceipt, SessionError> {
        let incoming = self.host.accept_incoming().await?;
        let connection = timeout(HANDSHAKE_TIMEOUT, incoming)
            .await
            .map_err(|_| SessionError::TimedOut("incoming connection"))?
            .map_err(SessionError::Incoming)?;
        self.host.transport.observe(&connection);
        let result = async {
            let (mut join_writer, mut join_reader) =
                self.host.transport.accept_bi(&connection).await?;
            let envelope = self.host.transport.read_frame(&mut join_reader).await?;
            self.accept_join_connection(connection.clone(), &mut join_writer, envelope)
                .await
        }
        .await;
        if result.is_err() {
            connection.close(0u8.into(), b"");
        }
        result
    }

    async fn accept_join_connection(
        &self,
        connection: Connection,
        join_writer: &mut SendStream,
        envelope: Envelope,
    ) -> Result<JoinReceipt, SessionError> {
        let mut admitted_peer_id = None;
        let mut returning = false;
        let result = async {
            // The roster decides before the handshake can welcome anybody. A revoked key is
            // turned away whatever the lock says -- that is what makes revoking durable
            // once the ticket has been forwarded. A locked session then turns away peers it
            // has never admitted, while letting admitted ones back through, so locking
            // never strands someone mid-session over a transient reconnect.
            // Resolved into a plain enum first: the lock guard must not be alive across
            // the refusal's await, or this whole accept future stops being `Send`.
            let refusal = {
                let coordinator_guard = self
                    .coordinator
                    .lock()
                    .map_err(|_| SessionError::PeerTask)?;
                let remote_id = connection.remote_id();
                let peer_id = remote_id.as_bytes();
                if coordinator_guard.is_revoked(peer_id) {
                    Some((LayoutRejectReason::Revoked, SessionError::MembershipRevoked))
                } else if coordinator_guard.is_locked()
                    && !coordinator_guard.is_admitted(peer_id)
                    && !join_identity(&envelope).is_some_and(|identity| {
                        coordinator_guard.is_admitted_machine(peer_id, identity)
                    })
                {
                    Some((LayoutRejectReason::Locked, SessionError::SessionLocked))
                } else {
                    None
                }
            };
            if let Some((reason, error)) = refusal {
                self.host.refuse_join(join_writer, reason).await?;
                self.host.drain_refusal(&connection).await;
                return Err(error);
            }
            // Refuse a full session *before* welcoming it. `admit_with_display_name`
            // below enforces the same limit, but only after `Welcome` has gone out --
            // so an over-cap peer was being told it was admitted and then dropped, and
            // all it could report was a lost connection.
            let (mut full, longest_away) = {
                let coordinator = self
                    .coordinator
                    .lock()
                    .map_err(|_| SessionError::PeerTask)?;
                (
                    coordinator.is_full_for(connection.remote_id().as_bytes()),
                    coordinator.longest_away(),
                )
            };
            // Somebody here now comes before a place kept for somebody who may not be back.
            if full && let Some(away) = longest_away {
                self.remove_departed(&away);
                full = false;
            }
            if full {
                self.host
                    .refuse_join(join_writer, LayoutRejectReason::Limit)
                    .await?;
                self.host.drain_refusal(&connection).await;
                return Err(SessionError::SessionFull);
            }
            let receipt = self
                .host
                .handshake_join(&connection, join_writer, envelope)
                .await?;
            {
                let mut coordinator_guard = self
                    .coordinator
                    .lock()
                    .map_err(|_| SessionError::PeerTask)?;
                returning = coordinator_guard.has_member(&receipt.admitted_peer_id);
                let membership = coordinator_guard.admit_with_identity(
                    receipt.admitted_peer_id.clone(),
                    receipt.endpoint_addr.clone(),
                    receipt.identity.clone(),
                )?;

                let state = membership
                    .commit
                    .state
                    .as_ref()
                    .ok_or(SessionError::InvalidPostWelcome)?;
                self.pane_server.replace_roster_from_layout(state)?;

                // Existing members see the authoritative membership commit before the joining
                // member receives its snapshot. The joiner snapshot already contains that commit.
                self.broadcast_commit(membership.commit.clone());
                if let Some(reject) = membership.invalidated_reservation {
                    self.send_reject(reject);
                }
            }
            {
                let mut coordinator_guard = self
                    .coordinator
                    .lock()
                    .map_err(|_| SessionError::PeerTask)?;
                coordinator_guard.remember_admitted(receipt.admitted_peer_id.clone());
                coordinator_guard
                    .remember_machine(&receipt.admitted_peer_id, receipt.identity.clone());
            }
            // A machine that presented this fleet's enrolment secret joins the
            // fleet record now, rather than waiting for somebody to be at this
            // machine holding a ten-minute window open. That wait is exactly
            // what makes `p2pmux pair` unusable from a provisioning script, and
            // the token is the consent the window was standing in for.
            //
            // Still only ever a machine that says it is one: an enrolment token
            // pasted into a laptop somebody is sitting at should put a *machine*
            // in your fleet or nothing.
            if receipt.enrolled && receipt.identity.kind.declared_machine() {
                // The *verified* machine id, never the one in the frame. A
                // fleet record keys ownership on this, so writing an unproved
                // one would let a token holder file itself under a machine it
                // is not — and `owns_machine` would believe it ever after.
                // Everywhere else gets this for free by going through a member
                // list; this path does not, so it asks here.
                let identity = receipt
                    .identity
                    .clone()
                    .verified_for(&receipt.admitted_peer_id);
                if let Err(error) = crate::pairing::enrol_machine(
                    &receipt.display_name,
                    &crate::machine_id::to_hex(&identity.machine_id),
                ) {
                    eprintln!("p2pmux node: failed to record an enrolled machine: {error}");
                }
            }
            if receipt.identity.kind.declared_machine() {
                let identity = receipt
                    .identity
                    .clone()
                    .verified_for(&receipt.admitted_peer_id);
                if let Err(error) = crate::pairing::pin_peers(&[crate::pairing::SeenMachine {
                    name: receipt.display_name.clone(),
                    machine_id: crate::machine_id::to_hex(&identity.machine_id),
                    kind: receipt.identity.kind,
                }]) {
                    eprintln!("p2pmux node: failed to pin an admitted machine: {error}");
                }
            }
            admitted_peer_id = Some(receipt.admitted_peer_id.clone());

            let (writer, reader) = self.transport_open_control(&connection).await?;
            let peer_id = receipt.admitted_peer_id.clone();
            let (mailbox, receivers) = ControlMailbox::new();
            let peer = ControlPeer::pending_reader(mailbox.clone(), connection.clone());
            let reader_abort = peer.reader_abort.clone();
            let replaced = self
                .peers
                .lock()
                .map_err(|_| SessionError::PeerTask)?
                .insert(peer_id.clone(), peer);
            if let Some(replaced) = replaced {
                replaced.shutdown();
            }
            let snapshot = self
                .coordinator
                .lock()
                .map_err(|_| SessionError::PeerTask)?
                .session_snapshot()?;
            mailbox
                .enqueue_initial(coordinator_envelope(
                    self.host.ticket().endpoint_addr().id.as_bytes(),
                    envelope::Body::SessionSnapshot(snapshot),
                ))
                .then_some(())
                .ok_or(SessionError::PeerTask)?;
            let rosters = self
                .coordinator
                .lock()
                .map_err(|_| SessionError::PeerTask)?
                .agent_rosters();
            for roster in rosters {
                mailbox
                    .enqueue_initial(coordinator_envelope(
                        self.host.ticket().endpoint_addr().id.as_bytes(),
                        envelope::Body::AgentRoster(roster),
                    ))
                    .then_some(())
                    .ok_or(SessionError::PeerTask)?;
            }
            // A joiner sees where everyone already is without waiting for them to move.
            let presence = self
                .coordinator
                .lock()
                .map_err(|_| SessionError::PeerTask)?
                .presence();
            if !presence.is_empty() {
                mailbox
                    .enqueue_initial(coordinator_envelope(
                        self.host.ticket().endpoint_addr().id.as_bytes(),
                        envelope::Body::PresenceRoster(PresenceRoster {
                            entries: presence,
                            session_name: self.host.session_name().to_owned(),
                        }),
                    ))
                    .then_some(())
                    .ok_or(SessionError::PeerTask)?;
            }

            let reader_task = tokio::spawn(layout_host_reader_task(
                reader,
                peer_id,
                self.departure(Some(connection.clone())),
                self.peers.clone(),
                self.reservation_timeout,
                self.fleet_invites.clone(),
                self.own_rejects.clone(),
            ));
            if let Ok(mut slot) = reader_abort.lock() {
                *slot = Some(reader_task.abort_handle());
            }
            tokio::spawn(layout_peer_writer_task(
                writer,
                receivers,
                receipt.admitted_peer_id.clone(),
                self.peers.clone(),
                Some(self.departure(Some(connection.clone()))),
            ));
            Ok(receipt)
        }
        .await;
        if result.is_err() {
            if let Some(peer_id) = admitted_peer_id {
                disconnect_or_remove(
                    &self.peers,
                    Some(&self.departure(Some(connection.clone()))),
                    &peer_id,
                    // One that had a place before this attempt keeps it.
                    if returning {
                        Ended::WentQuiet
                    } else {
                        Ended::Left
                    },
                );
            }
            // Close with the reason attached, so a refused peer can say why it was
            // turned away instead of only reporting that the connection went down.
            let reason = match &result {
                Err(error @ SessionError::SessionFull) => {
                    // We just wrote a refusal frame. Closing now would discard it --
                    // QUIC drops stream data that has not been acknowledged -- and the
                    // peer would be left reporting a bare "connection lost". The refused
                    // peer closes as soon as it reads the refusal, so wait for that.
                    let _ = tokio::time::timeout(Duration::from_secs(2), connection.closed()).await;
                    error.to_string()
                }
                _ => String::new(),
            };
            connection.close(0u8.into(), reason.as_bytes());
        }
        result
    }

    pub async fn close(&self) {
        self.host.close().await;
    }

    async fn transport_open_control(
        &self,
        connection: &Connection,
    ) -> Result<(crate::transport::FrameWriter, crate::transport::FrameReader), SessionError> {
        self.host
            .transport
            .open_framed_bi(connection)
            .await
            .map_err(Into::into)
    }

    fn broadcast_commit(&self, commit: LayoutCommit) {
        broadcast_commit_envelope(
            &self.peers,
            coordinator_envelope(
                self.host.ticket().endpoint_addr().id.as_bytes(),
                envelope::Body::LayoutCommit(commit),
            ),
        );
    }

    fn send_reject(&self, targeted: TargetedLayoutReject) {
        deliver_reject(
            &self.peers,
            self.host.ticket().endpoint_addr().id.as_bytes(),
            &self.own_rejects,
            targeted,
        );
    }
}

/// Sole endpoint-level acceptor for a shared-layout runtime. The caller owns roster replacement
/// and local pane registration on `PaneServer`; this type only authenticates and routes each new
/// connection.
#[derive(Clone)]
pub struct IncomingDispatcher {
    layout: SharedLayoutHost,
    panes: PaneServer,
}

impl IncomingDispatcher {
    pub fn new(layout: SharedLayoutHost, panes: PaneServer) -> Result<Self, SessionError> {
        if panes.local_peer_id != layout.host.transport.endpoint_id().as_bytes()
            || panes.session_id.as_slice() != layout.ticket().session_id()
        {
            return Err(SessionError::InvalidPostWelcome);
        }
        Ok(Self { layout, panes })
    }

    /// Continually accepts connections and dispatches each to an independently managed task.
    pub async fn accept_loop(&self) -> Result<(), SessionError> {
        self.accept_loop_with_timeout(HANDSHAKE_TIMEOUT).await
    }

    pub async fn accept_loop_with_timeout(
        &self,
        accept_timeout: Duration,
    ) -> Result<(), SessionError> {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                incoming = self.layout.host.transport.accept_incoming_with_timeout(accept_timeout) => {
                    let incoming = match incoming {
                        Ok(incoming) => incoming,
                        Err(TransportError::TimedOut("incoming accept")) => continue,
                        Err(error) => return Err(error.into()),
                    };
                    let dispatcher = self.clone();
                    tasks.spawn(async move {
                        let result = dispatcher.dispatch_incoming(incoming).await;
                        dispatcher.panes.report_service_result(
                            SessionServiceError::IncomingDispatcherConnection,
                            &result,
                        );
                    });
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
    }

    async fn dispatch_incoming(&self, incoming: Incoming) -> Result<(), SessionError> {
        let connection = timeout(HANDSHAKE_TIMEOUT, incoming)
            .await
            .map_err(|_| SessionError::TimedOut("incoming connection"))?
            .map_err(SessionError::Incoming)?;
        self.layout.host.transport.observe(&connection);
        let result = async {
            let (mut first_writer, mut first_reader) =
                self.layout.host.transport.accept_bi(&connection).await?;
            let envelope = self
                .layout
                .host
                .transport
                .read_frame(&mut first_reader)
                .await?;
            match envelope.body.as_ref() {
                Some(envelope::Body::Join(_)) => self
                    .layout
                    .accept_join_connection(connection.clone(), &mut first_writer, envelope)
                    .await
                    .map(|_| ()),
                Some(envelope::Body::PaneSubscribe(_)) => {
                    drop(first_writer);
                    self.panes
                        .serve_subscribe_connection(&connection, envelope)
                        .await
                }
                _ => Err(SessionError::InvalidPostWelcome),
            }
        }
        .await;
        match &result {
            Err(SessionError::Transport(TransportError::Protocol(
                ProtocolError::UnsupportedVersion(theirs),
            ))) => {
                self.layout
                    .note_refused_version(connection.remote_id(), *theirs);
                let reason = format!("{PROTOCOL_CLOSE_REASON}{PROTOCOL_VERSION}");
                connection.close(0u8.into(), reason.as_bytes());
            }
            Err(_) => connection.close(0u8.into(), b""),
            Ok(()) => {}
        }
        result
    }
}

fn expected_service_error(error: &SessionError) -> bool {
    matches!(
        error,
        SessionError::TimedOut(_)
            | SessionError::InvalidJoin
            | SessionError::InvalidJoinEndpointAddress
            | SessionError::InvalidWelcome
            | SessionError::UnauthenticatedPeer
            | SessionError::InvalidPostWelcome
            | SessionError::PeerTask
    )
}

/// Whether a serve loop ended because the subscriber hung up, rather than
/// because something went wrong.
///
/// A guest that detaches closes its connection, and which call notices depends
/// on what the host was doing at that instant. Reading the guest's next frame
/// fails, which is the common case -- but a host in the middle of pushing a
/// screen sees the close on the stream it was opening or writing instead. Same
/// event, three shapes; only the first was recognised, so a clean detach could
/// surface to the operator as a pane-connection error and redden a test that
/// asserts a served subscription ended cleanly.
///
/// Every close this protocol sends carries code 0, so a peer that closed with
/// any other code is saying something and is still worth reporting.
fn is_normal_peer_disconnect(result: &Result<(), SessionError>) -> bool {
    match result {
        Err(SessionError::Transport(TransportError::StreamRead(_))) => true,
        Err(SessionError::Transport(TransportError::Stream(error))) => is_graceful_close(error),
        Err(SessionError::Transport(TransportError::Write(WriteError::ConnectionLost(error)))) => {
            is_graceful_close(error)
        }
        _ => false,
    }
}

fn is_graceful_close(error: &ConnectionError) -> bool {
    match error {
        // Our own shutdown, racing a subscription that was still being served.
        ConnectionError::LocallyClosed => true,
        ConnectionError::ApplicationClosed(close) => close.error_code == VarInt::from_u32(0),
        _ => false,
    }
}

fn layout_queue_error<T>(error: mpsc::error::TrySendError<T>) -> LayoutControlQueueError {
    match error {
        mpsc::error::TrySendError::Full(_) => LayoutControlQueueError::Full,
        mpsc::error::TrySendError::Closed(_) => LayoutControlQueueError::Closed,
    }
}

fn coordinator_envelope(sender_peer_id: &[u8], body: envelope::Body) -> Envelope {
    Envelope {
        version: PROTOCOL_VERSION,
        sender_peer_id: sender_peer_id.to_vec(),
        body: Some(body),
    }
}

fn broadcast_envelope(peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>, envelope: Envelope) {
    let peers = match peers.lock() {
        Ok(peers) => peers,
        Err(_) => return,
    };
    for peer in peers.values() {
        // Full-state broadcasts are revisioned and supersede older ones, so each peer needs only
        // the latest state while its writer catches up. Layout commits are NOT in this class --
        // they are chain links and go through `broadcast_commit_envelope`.
        peer.mailbox.publish_state(envelope.clone());
    }
}

/// Send one invitation to every peer but the one it came from.
///
/// Relaying it back to the machine that made it would have that machine try to
/// join a session it is already coordinating.
///
/// Queued rather than published as state, and that distinction is the whole of
/// it: the state channel is latest-wins, so an invitation put there is quietly
/// replaced by the next layout snapshot — which arrives constantly. An
/// invitation that is superseded is an invitation nobody ever receives, and
/// that is exactly how this failed the first time it was run against a real
/// second machine.
fn enqueue_except(
    peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    except: &[u8],
    envelope: Envelope,
) -> usize {
    let peers = match peers.lock() {
        Ok(peers) => peers,
        Err(_) => return 0,
    };
    let mut sent = 0;
    for (peer_id, peer) in peers.iter() {
        if peer_id.as_slice() == except {
            continue;
        }
        // A peer whose queue is full is a peer that is already far behind; it
        // will hear about the session on the next announcement.
        if peer.mailbox.enqueue_targeted(envelope.clone()) {
            sent += 1;
        }
    }
    sent
}

/// Queue one layout commit for every peer, losslessly and in order.
///
/// A commit used to ride the latest-wins state slot, from when a layout broadcast was a
/// full revisioned snapshot and dropping a superseded one was free. It is now a link in a
/// signed chain: a peer that misses one fails `prev_hash` on the next and leaves the
/// session rather than draw a layout it cannot account for. Under a storm of structural
/// edits the coalescing slot dropped links exactly when commits were most frequent, so a
/// burst of edits could evict members.
///
/// A peer whose queue is full is disconnected deliberately. It is that far behind, and the
/// alternative -- skipping a link -- is the failure this exists to prevent.
fn broadcast_commit_envelope(
    peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    envelope: Envelope,
) {
    let mut peers = match peers.lock() {
        Ok(peers) => peers,
        Err(_) => return,
    };
    peers.retain(|_, peer| peer.mailbox.enqueue_commit(envelope.clone()));
}

fn broadcast_roster(peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>, envelope: Envelope) {
    let peers = match peers.lock() {
        Ok(peers) => peers,
        Err(_) => return,
    };
    for peer in peers.values() {
        // Roster updates supersede only older rosters, never pending layout commits.
        peer.mailbox.publish_roster(envelope.clone());
    }
}

fn broadcast_presence(peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>, envelope: Envelope) {
    let peers = match peers.lock() {
        Ok(peers) => peers,
        Err(_) => return,
    };
    for peer in peers.values() {
        // Safe to supersede an older presence roster because each one carries every
        // member, so the newest is always the whole truth.
        peer.mailbox.publish_presence(envelope.clone());
    }
}

fn send_to_peer(
    peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    peer_id: &[u8],
    envelope: Envelope,
) {
    let failed_peer = match peers.lock() {
        Ok(mut peers) => match peers.get(peer_id) {
            Some(peer) if peer.mailbox.enqueue_targeted(envelope) => None,
            Some(_) => peers.remove(peer_id),
            None => None,
        },
        Err(_) => return,
    };
    if let Some(peer) = failed_peer {
        peer.shutdown();
    }
}

fn remove_control_peer(peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>, peer_id: &[u8]) {
    let peer = peers
        .lock()
        .ok()
        .and_then(|mut peers| peers.remove(peer_id));
    if let Some(peer) = peer {
        peer.shutdown();
    }
}

#[derive(Clone)]
struct CoordinatorDeparture {
    coordinator: Arc<Mutex<LayoutCoordinator>>,
    coordinator_peer_id: Vec<u8>,
    pane_server: PaneServer,
    connection: Option<Connection>,
}

/// Why a member's control stream is over.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ended {
    /// It said goodbye, or broke the protocol. Its panes go with it.
    Left,
    /// Its link died, or it fell too far behind and was cut off. It may dial again.
    WentQuiet,
}

impl Ended {
    /// A peer that leaves closes its connection, and that close reaches us. Every other
    /// ending is the network's doing, or our own.
    fn from_close(reason: Option<ConnectionError>) -> Option<Self> {
        Some(match reason? {
            ConnectionError::ApplicationClosed(_) => Self::Left,
            _ => Self::WentQuiet,
        })
    }
}

fn disconnect_or_remove(
    peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    departure: Option<&CoordinatorDeparture>,
    peer_id: &[u8],
    ended: Ended,
) {
    let Some(departure) = departure else {
        remove_control_peer(peers, peer_id);
        return;
    };
    let CoordinatorDeparture {
        coordinator,
        coordinator_peer_id,
        pane_server,
        connection,
    } = departure;
    let Ok(mut coordinator) = coordinator.lock() else {
        remove_control_peer(peers, peer_id);
        return;
    };
    // The member may be back on a newer connection before the old one is given up on.
    if let Some(connection) = connection
        && let Ok(peers) = peers.lock()
        && peers
            .get(peer_id)
            .and_then(|peer| peer.connection.as_ref())
            .is_some_and(|current| current.stable_id() != connection.stable_id())
    {
        return;
    }
    remove_control_peer(peers, peer_id);
    if ended == Ended::WentQuiet {
        if !coordinator.is_away(peer_id)
            && let Some(since) = coordinator.mark_away(peer_id)
        {
            tokio::spawn(remove_if_still_away(
                peers.clone(),
                departure.clone(),
                peer_id.to_vec(),
                since,
                coordinator.away_grace,
            ));
            // Nobody is looking at a pane from a machine that is not answering.
            broadcast_presence(
                peers,
                coordinator_envelope(
                    coordinator_peer_id,
                    envelope::Body::PresenceRoster(coordinator.presence_roster()),
                ),
            );
        }
        return;
    }
    if let Ok(change) = coordinator.remove_member(peer_id) {
        if let Some(state) = change.commit.state.as_ref() {
            let _ = pane_server.replace_roster_from_layout(state);
        }
        broadcast_envelope(
            peers,
            coordinator_envelope(
                coordinator_peer_id,
                envelope::Body::LayoutCommit(change.commit),
            ),
        );
        if let Some(reject) = change.invalidated_reservation {
            send_to_peer(
                peers,
                &reject.peer_id,
                coordinator_envelope(
                    coordinator_peer_id,
                    envelope::Body::LayoutReject(reject.reject),
                ),
            );
        }
    }
}

/// Give up on a member that went quiet, unless it came back in the meantime.
async fn remove_if_still_away(
    peers: Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    mut departure: CoordinatorDeparture,
    peer_id: Vec<u8>,
    since: Instant,
    grace: Duration,
) {
    tokio::time::sleep(grace).await;
    let expired = departure
        .coordinator
        .lock()
        .is_ok_and(|coordinator| coordinator.away.get(&peer_id) == Some(&since));
    if expired {
        departure.connection = None;
        disconnect_or_remove(&peers, Some(&departure), &peer_id, Ended::Left);
    }
}

/// Who a join says it comes from. A claim until [`MemberIdentity::verified_for`] checks it.
fn claimed_identity(join: &crate::protocol::Join) -> MemberIdentity {
    MemberIdentity {
        display_name: join.display_name.clone(),
        kind: model_member_kind(join.member_kind),
        machine_id: join.machine_id.clone(),
        machine_proof: join.machine_proof.clone(),
    }
}

fn join_identity(envelope: &Envelope) -> Option<MemberIdentity> {
    match &envelope.body {
        Some(envelope::Body::Join(join)) => Some(claimed_identity(join)),
        _ => None,
    }
}

/// How a coordinator closes its control connections when it is ending its session on
/// purpose, as opposed to being lost.
///
/// A close code rather than a message: an older peer drops the connection on a message it
/// does not know, and reads any close code as the ordinary disconnect it always was.
const COORDINATOR_LEFT: VarInt = VarInt::from_u32(1);

fn coordinator_left(connection: &Connection) -> bool {
    matches!(
        connection.close_reason(),
        Some(ConnectionError::ApplicationClosed(close)) if close.error_code == COORDINATOR_LEFT
    )
}

/// Join a coordinator and establish the persistent member-to-coordinator layout stream.
pub async fn join_layout(
    transport: Transport,
    ticket: JoinTicket,
) -> Result<SharedLayoutMember, SessionError> {
    join_layout_with_display_name(transport, ticket, String::new()).await
}

pub async fn join_layout_with_display_name(
    transport: Transport,
    ticket: JoinTicket,
    display_name: String,
) -> Result<SharedLayoutMember, SessionError> {
    join_layout_with_display_name_and_timeout(transport, ticket, display_name, CONNECT_TIMEOUT)
        .await
}

pub async fn join_layout_with_display_name_and_timeout(
    transport: Transport,
    ticket: JoinTicket,
    display_name: String,
    connect_timeout: Duration,
) -> Result<SharedLayoutMember, SessionError> {
    let connection = transport
        .connect_with_timeout(ticket.endpoint_addr().clone(), connect_timeout)
        .await?;
    let result = async {
        let receipt =
            join_handshake_with_display_name(&transport, &connection, &ticket, display_name)
                .await?;
        let (writer, reader) = transport.accept_framed_bi(&connection).await?;
        let (events_tx, events) = mpsc::channel(128);
        let (outbound, outbound_rx) = mpsc::channel(64);
        let peer_id = transport.endpoint_id().as_bytes().to_vec();
        let coordinator_peer_id = receipt.coordinator_peer_id;
        let session_name = receipt.session_name;
        // Anchored on the endpoint key the ticket named and QUIC proved on this very
        // connection, rather than on the coordinator id the Welcome claimed: a peer that
        // could lie about the latter is exactly the one this verifier exists to catch.
        // The epoch comes from the welcome rather than starting at zero: a member joining a
        // session that has already changed hands has no way to read the takeovers it missed,
        // and entries sealed under the current epoch would otherwise all look wrong to it.
        // Shared rather than owned by the reader task: a member that ends up promoted has to
        // resume the ledger from the head it actually verified, and the reader is the only
        // thing that knows where that is.
        let verifier = Arc::new(Mutex::new(LedgerVerifier::at_epoch(
            ticket.session_id().to_vec(),
            ticket.endpoint_addr().id,
            receipt.coordinator_epoch,
        )));
        let tasks = vec![
            tokio::spawn(layout_member_reader_task(
                reader,
                events_tx,
                coordinator_peer_id.clone(),
                Arc::clone(&verifier),
                connection.clone(),
            )),
            tokio::spawn(layout_member_writer_task(
                writer,
                outbound_rx,
                peer_id.clone(),
            )),
        ];
        Ok(SharedLayoutMember {
            peer_id,
            coordinator_peer_id,
            coordinator_epoch: receipt.coordinator_epoch,
            verifier,
            session_name,
            events,
            signer: IntentSigner::new(ticket.session_id().to_vec(), transport.secret_key()),
            outbound,
            transport: transport.clone(),
            connection: connection.clone(),
            tasks,
        })
    }
    .await;
    // The connection is this function's to clean up. The transport is not, and used to be
    // closed here as well: harmless while the only caller bound one immediately beforehand
    // and gave up if the join failed, catastrophic once a running node reuses its own to
    // look for a coordinator. A single failed dial took the whole endpoint down with it --
    // every pane subscription, and any chance of this node going on to serve the session
    // itself -- and the only trace was panes reporting "Endpoint is closed" while the
    // takeover silently never happened.
    result.map_err(|error| {
        // What the host said comes first: closing it from here would replace that.
        let said = match &error {
            SessionError::Transport(_) => hung_up(&connection),
            _ => None,
        };
        connection.close(0u8.into(), b"");
        said.unwrap_or(error)
    })
}

async fn layout_peer_writer_task<W>(
    mut writer: W,
    ControlMailboxReceivers {
        mut initial_rx,
        mut state_rx,
        mut roster_rx,
        mut presence_rx,
        mut targeted_rx,
        mut commit_rx,
    }: ControlMailboxReceivers,
    peer_id: Vec<u8>,
    peers: Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    coordinator: Option<CoordinatorDeparture>,
) where
    W: ControlFrameSink + 'static,
{
    let Some(initial) = initial_rx.recv().await else {
        writer_ended(&peers, coordinator.as_ref(), &peer_id);
        return;
    };
    if !writer.write_control(&initial).await {
        writer_ended(&peers, coordinator.as_ref(), &peer_id);
        return;
    }
    while let Ok(initial) = initial_rx.try_recv() {
        if !writer.write_control(&initial).await {
            writer_ended(&peers, coordinator.as_ref(), &peer_id);
            return;
        }
    }
    let mut targeted_open = true;
    let mut commit_open = true;
    let mut state_open = true;
    let mut roster_open = true;
    let mut presence_open = true;
    let mut pending_targeted = None;
    let mut pending_commit: Option<SequencedEnvelope> = None;
    // Every latest-wins class shares one shape, so the send order below stays a
    // min-by-sequence over an array. Adding a class is one more slot here, not another
    // branch in a hand-written comparison that has to stay in sync with itself.
    let mut pending_watch: [Option<SequencedEnvelope>; WATCH_CLASSES] = [None, None, None];
    loop {
        if pending_targeted.is_none() {
            match targeted_rx.try_recv() {
                Ok(targeted) => pending_targeted = Some(targeted),
                Err(mpsc::error::TryRecvError::Disconnected) => targeted_open = false,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
        }
        if pending_commit.is_none() {
            match commit_rx.try_recv() {
                Ok(commit) => pending_commit = Some(commit),
                Err(mpsc::error::TryRecvError::Disconnected) => commit_open = false,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
        }
        if pending_watch[WATCH_STATE].is_none()
            && state_open
            && state_rx.has_changed().unwrap_or(false)
        {
            pending_watch[WATCH_STATE] = state_rx.borrow_and_update().clone();
        }
        if pending_watch[WATCH_ROSTER].is_none()
            && roster_open
            && roster_rx.has_changed().unwrap_or(false)
        {
            pending_watch[WATCH_ROSTER] = roster_rx.borrow_and_update().clone();
        }
        if pending_watch[WATCH_PRESENCE].is_none()
            && presence_open
            && presence_rx.has_changed().unwrap_or(false)
        {
            pending_watch[WATCH_PRESENCE] = presence_rx.borrow_and_update().clone();
        }

        let earliest_watch = pending_watch
            .iter()
            .enumerate()
            .filter_map(|(class, pending)| pending.as_ref().map(|item| (item.sequence, class)))
            .min();
        let earliest_ordered = [
            pending_targeted
                .as_ref()
                .map(|i| (i.sequence, OrderedLane::Targeted)),
            pending_commit
                .as_ref()
                .map(|i| (i.sequence, OrderedLane::Commit)),
        ]
        .into_iter()
        .flatten()
        .min();
        let next = match (earliest_watch, earliest_ordered) {
            (None, None) => {
                tokio::select! {
                    targeted = targeted_rx.recv(), if targeted_open => match targeted {
                        Some(targeted) => pending_targeted = Some(targeted),
                        None => targeted_open = false,
                    },
                    commit = commit_rx.recv(), if commit_open => match commit {
                        Some(commit) => pending_commit = Some(commit),
                        None => commit_open = false,
                    },
                    changed = state_rx.changed(), if state_open => match changed {
                        Ok(()) => pending_watch[WATCH_STATE] = state_rx.borrow_and_update().clone(),
                        Err(_) => state_open = false,
                    },
                    changed = roster_rx.changed(), if roster_open => match changed {
                        Ok(()) => pending_watch[WATCH_ROSTER] = roster_rx.borrow_and_update().clone(),
                        Err(_) => roster_open = false,
                    },
                    changed = presence_rx.changed(), if presence_open => match changed {
                        Ok(()) => {
                            pending_watch[WATCH_PRESENCE] =
                                presence_rx.borrow_and_update().clone();
                        }
                        Err(_) => presence_open = false,
                    },
                    else => return,
                }
                continue;
            }
            // Queued messages win ties: a targeted reply and a layout commit are both
            // sequences a peer is waiting on in order, while every watch class is
            // latest-wins state a newer message would have replaced anyway.
            (Some((watch_sequence, _)), Some((ordered, lane))) if ordered <= watch_sequence => {
                match lane {
                    OrderedLane::Targeted => pending_targeted.take(),
                    OrderedLane::Commit => pending_commit.take(),
                }
            }
            (None, Some((_, lane))) => match lane {
                OrderedLane::Targeted => pending_targeted.take(),
                OrderedLane::Commit => pending_commit.take(),
            },
            (Some((_, class)), _) => pending_watch[class].take(),
        };
        let Some(next) = next else {
            continue;
        };
        if !writer.write_control(&next.envelope).await {
            writer_ended(&peers, coordinator.as_ref(), &peer_id);
            return;
        }
    }
}

/// A write that failed on a connection nobody closed is one that timed out.
fn writer_ended(
    peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    departure: Option<&CoordinatorDeparture>,
    peer_id: &[u8],
) {
    let reason = departure
        .and_then(|departure| departure.connection.as_ref())
        .and_then(Connection::close_reason);
    let ended = Ended::from_close(reason).unwrap_or(Ended::WentQuiet);
    disconnect_or_remove(peers, departure, peer_id, ended);
}

async fn layout_member_writer_task(
    mut writer: crate::transport::FrameWriter,
    mut outbound: mpsc::Receiver<LayoutClientMessage>,
    peer_id: Vec<u8>,
) {
    while let Some(message) = outbound.recv().await {
        let body = match message {
            LayoutClientMessage::Request(request) => envelope::Body::LayoutRequest(*request),
            LayoutClientMessage::Ready(ready) => envelope::Body::PaneReady(ready),
            LayoutClientMessage::Failed(failed) => envelope::Body::PaneFailed(failed),
            LayoutClientMessage::AgentRoster(roster) => envelope::Body::AgentRoster(roster),
            LayoutClientMessage::Presence(presence) => envelope::Body::Presence(presence),
            LayoutClientMessage::FleetInvite(invite) => envelope::Body::FleetInvite(invite),
            LayoutClientMessage::DeclareKind(declared) => envelope::Body::DeclareKind(declared),
        };
        if writer
            .write_next(&coordinator_envelope(&peer_id, body))
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn layout_member_reader_task(
    mut reader: crate::transport::FrameReader,
    events_tx: mpsc::Sender<LayoutControlEvent>,
    coordinator_peer_id: Vec<u8>,
    verifier: Arc<Mutex<LedgerVerifier>>,
    connection: Connection,
) {
    while let Ok(Some(envelope)) = reader.read_next().await {
        if envelope.sender_peer_id != coordinator_peer_id {
            break;
        }
        let event = match envelope.body {
            Some(envelope::Body::SessionSnapshot(snapshot)) => {
                LayoutControlEvent::Snapshot(snapshot)
            }
            Some(envelope::Body::AgentRoster(roster)) => LayoutControlEvent::AgentRoster(roster),
            Some(envelope::Body::PresenceRoster(roster)) => LayoutControlEvent::Presence(roster),
            // Carried up with the peer that sent it: the invitation means
            // nothing without knowing whose it is, and the answer to "is that
            // one of my machines" is given locally against the pairing record.
            Some(envelope::Body::FleetInvite(invite)) => {
                crate::tui::debug_log::ui_debug_log(
                    "fleet_invite_read",
                    format_args!("ticket_len={}", invite.ticket.len()),
                );
                LayoutControlEvent::FleetInvite {
                    from_peer_id: invite.from_peer_id,
                    ticket: invite.ticket,
                }
            }
            Some(envelope::Body::PaneReservation(reservation)) => {
                LayoutControlEvent::Reservation(reservation)
            }
            Some(envelope::Body::LayoutCommit(commit)) => {
                // An unverifiable commit ends the session rather than being skipped. A
                // member that quietly ignored one would keep drawing a layout it can no
                // longer account for, which is worse than visibly losing the connection.
                let Some(entry) = commit.entry.as_ref() else {
                    break;
                };
                let accepted = verifier
                    .lock()
                    .map(|mut verifier| verifier.accept(entry).is_ok())
                    .unwrap_or(false);
                if !accepted {
                    break;
                }
                LayoutControlEvent::Commit(commit)
            }
            Some(envelope::Body::LayoutReject(reject)) => LayoutControlEvent::Reject(reject),
            other => {
                crate::tui::debug_log::ui_debug_log(
                    "member_reader_stopped",
                    format_args!("body={:?}", other.is_some()),
                );
                break;
            }
        };
        if events_tx.send(event).await.is_err() {
            return;
        }
    }
    let ended = if coordinator_left(&connection) {
        LayoutControlEvent::CoordinatorLeft
    } else {
        LayoutControlEvent::Disconnected
    };
    let _ = events_tx.send(ended).await;
}

#[allow(clippy::too_many_arguments)]
async fn layout_host_reader_task(
    mut reader: crate::transport::FrameReader,
    peer_id: Vec<u8>,
    departure: CoordinatorDeparture,
    peers: Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    reservation_timeout: Duration,
    fleet_invites: FleetInviteQueue,
    own_rejects: OwnRejectQueue,
) {
    let CoordinatorDeparture {
        coordinator,
        coordinator_peer_id,
        pane_server,
        connection,
    } = departure.clone();
    while let Ok(Some(envelope)) = reader.read_next().await {
        if envelope.sender_peer_id != peer_id {
            break;
        }
        match envelope.body {
            Some(envelope::Body::LayoutRequest(request)) => {
                let mut coordinator_guard = match coordinator.lock() {
                    Ok(coordinator) => coordinator,
                    Err(_) => break,
                };
                let response = coordinator_guard.handle_request(&peer_id, request);
                let reservation = match &response {
                    CoordinatorResponse::Reservation(reservation) => {
                        Some(reservation.reservation_id)
                    }
                    _ => None,
                };
                dispatch_coordinator_response(
                    &peers,
                    &peer_id,
                    &coordinator_peer_id,
                    &pane_server,
                    response,
                );
                drop(coordinator_guard);
                if let Some(reservation_id) = reservation {
                    tokio::spawn(reservation_expiry_task(
                        reservation_id,
                        reservation_timeout,
                        coordinator.clone(),
                        peers.clone(),
                        coordinator_peer_id.clone(),
                    ));
                }
            }
            Some(envelope::Body::PaneReady(ready)) => {
                let mut coordinator_guard = match coordinator.lock() {
                    Ok(coordinator) => coordinator,
                    Err(_) => break,
                };
                let response = coordinator_guard.handle_pane_ready(&peer_id, ready);
                dispatch_coordinator_response(
                    &peers,
                    &peer_id,
                    &coordinator_peer_id,
                    &pane_server,
                    response,
                );
                drop(coordinator_guard);
            }
            Some(envelope::Body::PaneFailed(failed)) => {
                let mut coordinator_guard = match coordinator.lock() {
                    Ok(coordinator) => coordinator,
                    Err(_) => break,
                };
                let reject = coordinator_guard.handle_pane_failed(&peer_id, failed);
                // The machine that asked may be this one, and `peers` holds
                // only the machines that connected *to* here — so its own id
                // would find nothing and the answer would be dropped in
                // silence. See `push_own_reject`.
                deliver_reject(&peers, &coordinator_peer_id, &own_rejects, reject);
                drop(coordinator_guard);
            }
            Some(envelope::Body::FleetInvite(invite)) => {
                // Stamped with the peer QUIC proved, not with whatever the
                // sender wrote: members see only what the coordinator relays,
                // so this is the one place the claim can be made true.
                let invite = crate::protocol::FleetInvite {
                    ticket: invite.ticket,
                    from_peer_id: peer_id.clone(),
                };
                push_fleet_invite(
                    &fleet_invites,
                    invite.from_peer_id.clone(),
                    invite.ticket.clone(),
                );
                enqueue_except(
                    &peers,
                    &peer_id,
                    coordinator_envelope(&coordinator_peer_id, envelope::Body::FleetInvite(invite)),
                );
            }
            Some(envelope::Body::DeclareKind(declared)) => {
                // The peer QUIC proved, never the id in the frame.
                let change = match coordinator.lock() {
                    Ok(mut coordinator) => {
                        coordinator.declare_member_kind(&peer_id, model_member_kind(declared.kind))
                    }
                    Err(_) => break,
                };
                if let Ok(Some(change)) = change {
                    if let Some(state) = change.commit.state.as_ref() {
                        let _ = pane_server.replace_roster_from_layout(state);
                    }
                    broadcast_envelope(
                        &peers,
                        coordinator_envelope(
                            &coordinator_peer_id,
                            envelope::Body::LayoutCommit(change.commit),
                        ),
                    );
                    if let Some(reject) = change.invalidated_reservation {
                        deliver_reject(&peers, &coordinator_peer_id, &own_rejects, reject);
                    }
                }
            }
            Some(envelope::Body::AgentRoster(roster)) => {
                let accepted = match coordinator.lock() {
                    Ok(mut coordinator) => coordinator.accept_agent_roster(&peer_id, roster),
                    Err(_) => break,
                };
                if let Some(roster) = accepted {
                    broadcast_roster(
                        &peers,
                        coordinator_envelope(
                            &coordinator_peer_id,
                            envelope::Body::AgentRoster(roster),
                        ),
                    );
                }
            }
            Some(envelope::Body::Presence(presence)) => {
                // Re-broadcast the whole set rather than the one entry that moved, so a
                // peer whose writer is behind can drop all but the newest message and
                // still be correct about everybody.
                let Ok(mut coordinator) = coordinator.lock() else {
                    break;
                };
                if coordinator.accept_presence(&peer_id, presence).is_some() {
                    // Under the same lock as `rename_session`, so this roster
                    // cannot carry a name that rename has already replaced.
                    let roster = coordinator.presence_roster();
                    broadcast_presence(
                        &peers,
                        coordinator_envelope(
                            &coordinator_peer_id,
                            envelope::Body::PresenceRoster(roster),
                        ),
                    );
                }
            }
            _ => break,
        }
    }
    // A stream that stopped on a connection still open is a peer breaking the protocol.
    let reason = connection.as_ref().and_then(Connection::close_reason);
    let ended = Ended::from_close(reason).unwrap_or(Ended::Left);
    disconnect_or_remove(&peers, Some(&departure), &peer_id, ended);
}

async fn reservation_expiry_task(
    reservation_id: u64,
    reservation_timeout: Duration,
    coordinator: Arc<Mutex<LayoutCoordinator>>,
    peers: Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    coordinator_peer_id: Vec<u8>,
) {
    tokio::time::sleep(reservation_timeout).await;
    let Ok(mut coordinator) = coordinator.lock() else {
        return;
    };
    let Ok(Some(reject)) = coordinator.expire_reservation_if_at(reservation_id, Instant::now())
    else {
        return;
    };
    send_to_peer(
        &peers,
        &reject.peer_id,
        coordinator_envelope(
            &coordinator_peer_id,
            envelope::Body::LayoutReject(reject.reject),
        ),
    );
}

fn dispatch_coordinator_response(
    peers: &Arc<Mutex<BTreeMap<Vec<u8>, ControlPeer>>>,
    requester_peer_id: &[u8],
    coordinator_peer_id: &[u8],
    pane_server: &PaneServer,
    response: CoordinatorResponse,
) {
    match response {
        // To the machine that has to spawn the pty, which is not always the one
        // that asked. A reservation sent back to the requester for a pane on
        // someone else's machine would sit there until it timed out.
        CoordinatorResponse::Reservation(reservation) => {
            let host = if reservation.host_peer_id.is_empty() {
                requester_peer_id.to_vec()
            } else {
                reservation.host_peer_id.clone()
            };
            send_to_peer(
                peers,
                &host,
                coordinator_envelope(
                    coordinator_peer_id,
                    envelope::Body::PaneReservation(reservation),
                ),
            )
        }
        CoordinatorResponse::Commit(commit) => {
            if let Some(state) = commit.state.as_ref() {
                let _ = pane_server.replace_roster_from_layout(state);
            }
            broadcast_envelope(
                peers,
                coordinator_envelope(coordinator_peer_id, envelope::Body::LayoutCommit(commit)),
            )
        }
        CoordinatorResponse::Reject(reject) => send_to_peer(
            peers,
            requester_peer_id,
            coordinator_envelope(coordinator_peer_id, envelope::Body::LayoutReject(reject)),
        ),
    }
}

fn join_peer_task(
    result: Result<Result<(), SessionError>, tokio::task::JoinError>,
) -> Result<(), SessionError> {
    result.map_err(|_| SessionError::PeerTask)?
}

async fn serve_direct_pane_streams(
    transport: &Transport,
    connection: &Connection,
    remote_peer_id: Vec<u8>,
    pane: HostPaneChannels,
    active: Arc<AtomicBool>,
) -> Result<(), SessionError> {
    let (screen_writer, _) = transport.open_framed_bi(connection).await?;
    let screen_task = tokio::spawn(screen_writer_task(
        screen_writer,
        pane.screen_rx,
        pane.pane_id.clone(),
        pane.host_peer_id.clone(),
        true,
    ));
    let (lease_writer, _) = match transport.open_framed_bi(connection).await {
        Ok(streams) => streams,
        Err(error) => {
            screen_task.abort();
            return Err(error.into());
        }
    };
    let lease_task = tokio::spawn(lease_writer_task(
        pane.host_peer_id.clone(),
        pane.lease_rx,
        pane.pane_id.clone(),
        lease_writer,
    ));
    let control_transport = transport.clone();
    let control_connection = connection.clone();
    let control_task = tokio::spawn(async move {
        let (_, control_reader) = control_transport
            .accept_framed_bi_when_ready(&control_connection)
            .await?;
        // A guest's first stream is the one it types on. Any after that are it scrolling back.
        tokio::select! {
            result = control_reader_task(
                control_reader,
                remote_peer_id.clone(),
                pane.pane_id.clone(),
                pane.control_tx.clone(),
                Some(active.clone()),
            ) => result,
            result = serve_histories(
                &control_transport,
                &control_connection,
                HistoryReader {
                    guest_peer_id: &remote_peer_id,
                    host_peer_id: &pane.host_peer_id,
                    pane_id: &pane.pane_id,
                    control_tx: &pane.control_tx,
                    active: &active,
                },
            ) => result,
        }
    });
    let mut screen_task = screen_task;
    let mut lease_task = lease_task;
    let mut control_task = control_task;
    let result = tokio::select! {
        result = &mut screen_task => join_peer_task(result),
        result = &mut lease_task => join_peer_task(result),
        result = &mut control_task => join_peer_task(result),
    };
    screen_task.abort();
    lease_task.abort();
    control_task.abort();
    result
}

/// About how much of a pane's history goes in one page: a few hundred rows, so the first is
/// there quickly and live output is never stuck behind a long one.
const HISTORY_PAGE_BYTES: usize = 32 * 1024;

/// Who is reading which pane's history.
#[derive(Clone, Copy)]
struct HistoryReader<'a> {
    guest_peer_id: &'a [u8],
    host_peer_id: &'a [u8],
    pane_id: &'a [u8],
    control_tx: &'a mpsc::Sender<HostControlEvent>,
    active: &'a AtomicBool,
}

/// Answer one guest's requests to scroll back in one pane, until its connection ends.
///
/// One stream at a time, so a guest holds at most one copy of a pane's history here. One that
/// goes wrong ends that look back and nothing else.
async fn serve_histories(
    transport: &Transport,
    connection: &Connection,
    reader: HistoryReader<'_>,
) -> Result<(), SessionError> {
    loop {
        let (writer, requests) = transport.accept_framed_bi_when_ready(connection).await?;
        let _ = serve_history(writer, requests, reader).await;
    }
}

async fn serve_history(
    mut writer: crate::transport::FrameWriter,
    mut requests: crate::transport::FrameReader,
    reader: HistoryReader<'_>,
) -> Result<(), SessionError> {
    writer.yield_to_other_streams();
    let mut history: Option<Box<FrozenHistory>> = None;
    let mut sent = 0;
    while let Some(envelope) = requests.read_next().await? {
        let rows = match envelope.body {
            Some(envelope::Body::HistoryRequest(request))
                if envelope.sender_peer_id == reader.guest_peer_id
                    && request.pane_id == reader.pane_id
                    && reader.active.load(Ordering::Acquire) =>
            {
                request.rows
            }
            _ => return Err(SessionError::InvalidPostWelcome),
        };
        let history = match &mut history {
            Some(history) => history,
            None => {
                let (reply, frozen) = oneshot::channel();
                reader
                    .control_tx
                    .send(HostControlEvent::ReadHistory { reply })
                    .await
                    .map_err(|_| SessionError::PeerTask)?;
                crate::io_wait::pulse();
                history.insert(frozen.await.map_err(|_| SessionError::PeerTask)?)
            }
        };
        let visible = history.all_rows() - history.total_rows();
        let target = visible + rows.min(history.total_rows());
        while (sent as u64) < target {
            let page = history.page(reader.pane_id, sent, HISTORY_PAGE_BYTES);
            sent += page.rows.len();
            writer
                .write_next(&Envelope {
                    version: PROTOCOL_VERSION,
                    sender_peer_id: reader.host_peer_id.to_vec(),
                    body: Some(envelope::Body::HistoryPage(page)),
                })
                .await?;
        }
    }
    Ok(())
}

/// How often a caught-up guest is handed a full snapshot anyway.
///
/// A missed delta is not asked for again, so this is the resync. The screen
/// itself is pushed as it changes. Half a second of full frames, in both
/// directions, was several UDP packets a second from a pane sitting at a prompt.
const SCREEN_RESYNC_INTERVAL: Duration = Duration::from_secs(5);

/// The longest a screen that is not changing goes without being sent again.
const SCREEN_RESYNC_LONGEST: Duration = Duration::from_secs(60);

/// How long to wait before sending an unchanged screen again, having waited `last`.
///
/// Longer each time. A resync repairs what the last change left wrong, so the ones that follow
/// say the same thing once more, and a full screen every five seconds was most of what an idle
/// session sent (issue #214).
fn next_resync(last: Duration) -> Duration {
    last.saturating_mul(2).min(SCREEN_RESYNC_LONGEST)
}

async fn screen_writer_task(
    mut writer: crate::transport::FrameWriter,
    mut screen_rx: watch::Receiver<ScreenFrame>,
    pane_id: Vec<u8>,
    host_peer_id: Vec<u8>,
    serves_history: bool,
) -> Result<(), SessionError> {
    let initial = screen_rx.borrow().clone();
    write_snapshot(
        &mut writer,
        &pane_id,
        &host_peer_id,
        &initial,
        serves_history,
    )
    .await?;
    let mut last_sent_sequence = initial.sequence;
    let mut wait = SCREEN_RESYNC_INTERVAL;
    let resync = tokio::time::sleep(wait);
    tokio::pin!(resync);
    loop {
        tokio::select! {
            changed = screen_rx.changed() => {
                changed.map_err(|_| SessionError::PeerTask)?;
                if wait != SCREEN_RESYNC_INTERVAL {
                    wait = SCREEN_RESYNC_INTERVAL;
                    resync.as_mut().reset(tokio::time::Instant::now() + wait);
                }
                let frame = screen_rx.borrow_and_update().clone();
                if screen_send_plan(last_sent_sequence, &frame, false) == ScreenSendPlan::Snapshot {
                    write_snapshot(&mut writer, &pane_id, &host_peer_id, &frame, serves_history).await?;
                } else {
                    writer.write_next(&Envelope {
                        version: PROTOCOL_VERSION,
                        sender_peer_id: host_peer_id.clone(),
                        body: Some(envelope::Body::Delta(Delta {
                            pane_id: pane_id.clone(),
                            host_peer_id: host_peer_id.clone(),
                            base_sequence: frame.base_sequence,
                            sequence: frame.sequence,
                            changes: frame.delta.to_vec(),
                            kitty_keyboard_active: frame.kitty_keyboard_active,
                        })),
                    }).await?;
                }
                last_sent_sequence = frame.sequence;
            }
            () = &mut resync => {
                wait = next_resync(wait);
                resync.as_mut().reset(tokio::time::Instant::now() + wait);
                let frame = screen_rx.borrow().clone();
                if screen_send_plan(last_sent_sequence, &frame, true) == ScreenSendPlan::Snapshot {
                    write_snapshot(&mut writer, &pane_id, &host_peer_id, &frame, serves_history).await?;
                }
                last_sent_sequence = frame.sequence;
            }
        }
    }
}

async fn write_snapshot(
    writer: &mut crate::transport::FrameWriter,
    pane_id: &[u8],
    host_peer_id: &[u8],
    frame: &ScreenFrame,
    serves_history: bool,
) -> Result<(), SessionError> {
    writer
        .write_next(&Envelope {
            version: PROTOCOL_VERSION,
            sender_peer_id: host_peer_id.to_vec(),
            body: Some(envelope::Body::Snapshot(Snapshot {
                pane_id: pane_id.to_vec(),
                host_peer_id: host_peer_id.to_vec(),
                sequence: frame.sequence,
                screen: frame.snapshot.to_vec(),
                kitty_keyboard_active: frame.kitty_keyboard_active,
                serves_history,
            })),
        })
        .await
        .map_err(Into::into)
}

async fn lease_writer_task(
    sender_peer_id: Vec<u8>,
    mut lease_rx: watch::Receiver<LeaseState>,
    pane_id: Vec<u8>,
    mut writer: crate::transport::FrameWriter,
) -> Result<(), SessionError> {
    loop {
        let lease = lease_rx.borrow_and_update().clone();
        writer
            .write_next(&Envelope {
                version: PROTOCOL_VERSION,
                sender_peer_id: sender_peer_id.clone(),
                body: Some(envelope::Body::ControlLease(ControlLease {
                    pane_id: pane_id.clone(),
                    controller_peer_id: lease.controller_peer_id,
                    lease_epoch: lease.epoch,
                })),
            })
            .await?;
        lease_rx
            .changed()
            .await
            .map_err(|_| SessionError::PeerTask)?;
    }
}

async fn control_reader_task(
    mut reader: crate::transport::FrameReader,
    peer_id: Vec<u8>,
    pane_id: Vec<u8>,
    control_tx: mpsc::Sender<HostControlEvent>,
    active: Option<Arc<AtomicBool>>,
) -> Result<(), SessionError> {
    while let Some(envelope) = reader.read_next().await? {
        if envelope.sender_peer_id != peer_id {
            return Err(SessionError::UnauthenticatedPeer);
        }
        let event = match envelope.body {
            Some(envelope::Body::Input(input)) if input.pane_id == pane_id => {
                HostControlEvent::Input {
                    peer_id: peer_id.clone(),
                    input,
                }
            }
            Some(envelope::Body::TakeControl(request))
                if request.pane_id == pane_id && request.requester_peer_id == peer_id =>
            {
                HostControlEvent::TakeControl {
                    peer_id: peer_id.clone(),
                    request,
                }
            }
            Some(envelope::Body::ReleaseControl(release)) if release.pane_id == pane_id => {
                HostControlEvent::ReleaseControl {
                    peer_id: peer_id.clone(),
                }
            }
            _ => return Err(SessionError::InvalidPostWelcome),
        };
        if active
            .as_ref()
            .is_some_and(|active| !active.load(Ordering::Acquire))
        {
            return Err(SessionError::InvalidPostWelcome);
        }
        control_tx
            .send(event)
            .await
            .map_err(|_| SessionError::PeerTask)?;
    }
    Ok(())
}

pub async fn join_once(
    transport: Transport,
    ticket: JoinTicket,
) -> Result<JoinReceipt, SessionError> {
    let result = async {
        let connection = transport.connect(ticket.endpoint_addr().clone()).await?;
        let result = join_connected(&transport, &connection, &ticket).await;
        connection.close(0u8.into(), b"");
        result
    }
    .await;
    transport.close().await;
    result
}

pub async fn join_pane(
    transport: Transport,
    ticket: JoinTicket,
) -> Result<GuestPane, SessionError> {
    let connection = transport.connect(ticket.endpoint_addr().clone()).await?;
    let result = async {
        let receipt = join_handshake(&transport, &connection, &ticket).await?;
        let host_peer_id = receipt.coordinator_peer_id;
        let (_screen_send, screen_reader) = transport.accept_framed_bi(&connection).await?;
        let (control_writer, control_reader) = transport.accept_framed_bi(&connection).await?;
        let (events_tx, events) = mpsc::channel(128);
        let (control_tx, control_rx) = mpsc::channel(256);
        let peer_id = transport.endpoint_id().as_bytes().to_vec();
        let pane_id = DEFAULT_PANE_ID.to_vec();
        let tasks = vec![
            tokio::spawn(guest_screen_reader_task(
                screen_reader,
                events_tx.clone(),
                pane_id.clone(),
                host_peer_id.clone(),
            )),
            tokio::spawn(guest_lease_reader_task(
                control_reader,
                events_tx,
                pane_id.clone(),
                host_peer_id.clone(),
            )),
            tokio::spawn(guest_control_writer_task(
                control_writer,
                control_rx,
                peer_id.clone(),
                pane_id.clone(),
            )),
        ];
        Ok(GuestPane {
            pane_id: pane_id.clone(),
            host_peer_id,
            events,
            controls: GuestControlSender {
                peer_id,
                pane_id,
                control_tx,
            },
            transport: transport.clone(),
            connection: connection.clone(),
            close_transport: true,
            tasks,
        })
    }
    .await;
    if result.is_err() {
        connection.close(0u8.into(), b"");
        transport.close().await;
    }
    result
}

/// Subscribe directly to a pane's registered owner. The caller retains ownership of `transport`
/// so it can keep independent pane connections open to multiple hosts.
pub async fn subscribe_pane(
    transport: Transport,
    session_id: Vec<u8>,
    host_endpoint: EndpointAddr,
    descriptor: PaneDescriptor,
) -> Result<GuestPane, SessionError> {
    if session_id.is_empty()
        || descriptor.pane_id == 0
        || descriptor.host_peer_id != host_endpoint.id.as_bytes()
    {
        return Err(SessionError::InvalidPostWelcome);
    }
    let connection = transport.connect(host_endpoint.clone()).await?;
    let result = async {
        if connection.remote_id() != host_endpoint.id {
            return Err(SessionError::UnauthenticatedPeer);
        }
        let peer_id = transport.endpoint_id().as_bytes().to_vec();
        let (mut subscribe_writer, _subscribe_reader) = transport.open_bi(&connection).await?;
        transport
            .write_frame(
                &mut subscribe_writer,
                &Envelope {
                    version: PROTOCOL_VERSION,
                    sender_peer_id: peer_id.clone(),
                    body: Some(envelope::Body::PaneSubscribe(PaneSubscribe {
                        session_id,
                        peer_id: peer_id.clone(),
                        pane_id: descriptor.pane_id,
                    })),
                },
            )
            .await?;
        let (_screen_writer, screen_reader) = transport.accept_framed_bi(&connection).await?;
        let (_lease_writer, lease_reader) = transport.accept_framed_bi(&connection).await?;
        let (control_writer, _control_reader) = transport.open_framed_bi(&connection).await?;
        let (events_tx, events) = mpsc::channel(128);
        let (control_tx, control_rx) = mpsc::channel(256);
        let pane_id = pane_wire_id(descriptor.pane_id);
        let host_peer_id = descriptor.host_peer_id;
        let tasks = vec![
            tokio::spawn(guest_screen_reader_task(
                screen_reader,
                events_tx.clone(),
                pane_id.clone(),
                host_peer_id.clone(),
            )),
            tokio::spawn(guest_lease_reader_task(
                lease_reader,
                events_tx,
                pane_id.clone(),
                host_peer_id.clone(),
            )),
            tokio::spawn(guest_control_writer_task(
                control_writer,
                control_rx,
                peer_id.clone(),
                pane_id.clone(),
            )),
        ];
        Ok(GuestPane {
            pane_id: pane_id.clone(),
            host_peer_id,
            events,
            controls: GuestControlSender {
                peer_id,
                pane_id,
                control_tx,
            },
            transport: transport.clone(),
            connection: connection.clone(),
            close_transport: false,
            tasks,
        })
    }
    .await;
    if result.is_err() {
        connection.close(0u8.into(), b"");
    }
    result
}

async fn join_connected(
    transport: &Transport,
    connection: &Connection,
    ticket: &JoinTicket,
) -> Result<JoinReceipt, SessionError> {
    join_handshake(transport, connection, ticket).await
}

async fn join_handshake(
    transport: &Transport,
    connection: &Connection,
    ticket: &JoinTicket,
) -> Result<JoinReceipt, SessionError> {
    join_handshake_with_display_name(transport, connection, ticket, String::new()).await
}

async fn join_handshake_with_display_name(
    transport: &Transport,
    connection: &Connection,
    ticket: &JoinTicket,
    display_name: String,
) -> Result<JoinReceipt, SessionError> {
    let client_id = transport.endpoint_id();
    if connection.remote_id() != ticket.endpoint_addr().id {
        return Err(SessionError::UnauthenticatedPeer);
    }
    let (mut send, mut recv) = transport.open_bi(connection).await?;
    transport
        .write_frame(
            &mut send,
            &Envelope {
                version: PROTOCOL_VERSION,
                sender_peer_id: client_id.as_bytes().to_vec(),
                body: Some(envelope::Body::Join(Join {
                    session_id: ticket.session_id().to_vec(),
                    peer_id: client_id.as_bytes().to_vec(),
                    endpoint_addr: serde_json::to_vec(&transport.endpoint_addr())
                        .expect("endpoint address should serialize"),
                    display_name,
                    member_kind: wire_member_kind(local_member_kind()) as i32,
                    machine_id: crate::machine_id::machine_id(),
                    machine_proof: crate::machine_id::prove(client_id.as_bytes()),
                    // Whatever `p2pmux enroll <token>` wrote here, and empty on
                    // every machine that was never given one.
                    enrol_secret: crate::pairing::load_or_empty()
                        .enrol
                        .map(|token| token.secret)
                        .unwrap_or_default(),
                })),
            },
        )
        .await?;
    let envelope = transport.read_frame(&mut recv).await?;
    let sender_peer_id = envelope.sender_peer_id;
    let welcome = match envelope.body {
        Some(envelope::Body::Welcome(welcome)) => welcome,
        // A coordinator that will not admit us says so instead of welcoming us.
        Some(envelope::Body::LayoutReject(reject)) => {
            return Err(match LayoutRejectReason::try_from(reject.reason) {
                Ok(LayoutRejectReason::Limit) => SessionError::SessionFull,
                Ok(LayoutRejectReason::Locked) => SessionError::SessionLocked,
                Ok(LayoutRejectReason::Revoked) => SessionError::MembershipRevoked,
                _ => SessionError::JoinRefused,
            });
        }
        _ => return Err(SessionError::InvalidWelcome),
    };
    validate_welcome(&sender_peer_id, &welcome, ticket, client_id)?;
    Ok(JoinReceipt {
        session_id: welcome.session_id,
        admitted_peer_id: welcome.admitted_peer_id,
        coordinator_peer_id: welcome.coordinator_peer_id,
        endpoint_addr: ticket.endpoint_addr().clone(),
        display_name: String::new(),
        // This receipt describes the coordinator we just joined, not us. What
        // it is gets read off the member list it sends back, not guessed here.
        identity: crate::layout::MemberIdentity::default(),
        session_name: welcome.session_name,
        coordinator_epoch: welcome.coordinator_epoch,
        // A question the coordinator answers about *us*, and this receipt is
        // the one we build about *it*.
        enrolled: false,
    })
}

async fn guest_screen_reader_task(
    mut reader: crate::transport::FrameReader,
    events_tx: mpsc::Sender<GuestEvent>,
    pane_id: Vec<u8>,
    host_peer_id: Vec<u8>,
) {
    let mut sequence = None;
    while let Ok(Some(envelope)) = reader.read_next().await {
        if envelope.sender_peer_id != host_peer_id {
            break;
        }
        match envelope.body {
            Some(envelope::Body::Snapshot(snapshot))
                if snapshot.pane_id == pane_id && snapshot.host_peer_id == host_peer_id =>
            {
                sequence = Some(snapshot.sequence);
                let _ = events_tx.try_send(GuestEvent::ScreenSnapshot(snapshot));
            }
            Some(envelope::Body::Delta(delta))
                if delta.pane_id == pane_id && delta.host_peer_id == host_peer_id =>
            {
                if sequence == Some(delta.base_sequence) {
                    sequence = Some(delta.sequence);
                    let _ = events_tx.try_send(GuestEvent::ScreenDelta(delta));
                } else {
                    let _ = events_tx.try_send(GuestEvent::ScreenGap {
                        expected_base: sequence,
                        received_base: delta.base_sequence,
                    });
                }
            }
            _ => break,
        }
    }
    let _ = events_tx.send(GuestEvent::Disconnected).await;
}

async fn guest_lease_reader_task(
    mut reader: crate::transport::FrameReader,
    events_tx: mpsc::Sender<GuestEvent>,
    pane_id: Vec<u8>,
    host_peer_id: Vec<u8>,
) {
    while let Ok(Some(envelope)) = reader.read_next().await {
        match envelope.body {
            Some(envelope::Body::ControlLease(lease))
                if envelope.sender_peer_id == host_peer_id && lease.pane_id == pane_id =>
            {
                if events_tx.send(GuestEvent::Lease(lease)).await.is_err() {
                    return;
                }
            }
            _ => break,
        }
    }
    let _ = events_tx.send(GuestEvent::Disconnected).await;
}

async fn guest_control_writer_task(
    mut writer: crate::transport::FrameWriter,
    mut control_rx: mpsc::Receiver<GuestControlCommand>,
    peer_id: Vec<u8>,
    pane_id: Vec<u8>,
) {
    while let Some(command) = control_rx.recv().await {
        let bodies = match command {
            GuestControlCommand::TakeControl(known_lease_epoch) => {
                vec![envelope::Body::TakeControl(TakeControl {
                    pane_id: pane_id.clone(),
                    requester_peer_id: peer_id.clone(),
                    known_lease_epoch,
                })]
            }
            GuestControlCommand::Input(lease_epoch, data) => {
                input_bodies(&pane_id, lease_epoch, &data)
            }
            GuestControlCommand::ReleaseControl => {
                vec![envelope::Body::ReleaseControl(ReleaseControl {
                    pane_id: pane_id.clone(),
                })]
            }
        };
        for body in bodies {
            if writer
                .write_next(&Envelope {
                    version: PROTOCOL_VERSION,
                    sender_peer_id: peer_id.clone(),
                    body: Some(body),
                })
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// One burst of input as the frames that carry it.
///
/// A frame holds [`MAX_INPUT_BYTES`] and the host ends a subscription that
/// sends more, so a long paste used to take the pane down with it.
fn input_bodies(pane_id: &[u8], lease_epoch: u64, data: &[u8]) -> Vec<envelope::Body> {
    data.chunks(MAX_INPUT_BYTES)
        .map(|chunk| {
            envelope::Body::Input(Input {
                pane_id: pane_id.to_vec(),
                lease_epoch,
                data: chunk.to_vec(),
            })
        })
        .collect()
}

fn validate_welcome(
    sender_peer_id: &[u8],
    welcome: &Welcome,
    ticket: &JoinTicket,
    client_id: EndpointId,
) -> Result<(), SessionError> {
    let coordinator = ticket.endpoint_addr().id.as_bytes();
    if sender_peer_id != coordinator
        || welcome.coordinator_peer_id.as_slice() != coordinator
        || welcome.session_id.as_slice() != ticket.session_id()
        || welcome.admitted_peer_id.as_slice() != client_id.as_bytes()
    {
        return Err(SessionError::UnauthenticatedPeer);
    }
    Ok(())
}

#[cfg(test)]
mod control_queue_tests {
    use std::{future::Future, pin::Pin};

    use super::*;
    use crate::protocol::{AgentRosterEntry, AgentRosterState};

    async fn loopback_transport() -> Transport {
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("localhost address")
            .alpns(vec![crate::transport::ALPN.to_vec()])
            .bind()
            .await
            .expect("loopback endpoint");
        Transport::from_endpoint(endpoint)
    }

    /// Wait until the coordinator holds `peer_id`'s control stream, and hand it over.
    async fn attached_connection(host: &SharedLayoutHost, peer_id: &[u8]) -> Connection {
        for _ in 0..400 {
            let connection = host
                .peers
                .lock()
                .unwrap()
                .get(peer_id)
                .and_then(|peer| peer.connection.clone());
            if let Some(connection) = connection {
                return connection;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the member never attached");
    }

    fn is_member(host: &SharedLayoutHost, peer_id: &[u8]) -> bool {
        host.coordinator.lock().unwrap().has_member(peer_id)
    }

    /// Issue #152: a guest's panes were closed after thirty seconds without a network.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_whose_link_died_keeps_its_place_until_the_grace_runs_out() {
        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            24,
            80,
        )
        .expect("shared host");
        let dispatcher = host
            .incoming_dispatcher(host.pane_server())
            .expect("dispatcher");
        let dispatcher = tokio::spawn(async move { dispatcher.accept_loop().await });
        let transport = loopback_transport().await;
        let peer_id = transport.endpoint_id().as_bytes().to_vec();
        let first = join_layout(transport.clone(), host.ticket().clone())
            .await
            .expect("member joins");
        let old = attached_connection(&host, &peer_id).await;

        disconnect_or_remove(
            &host.peers,
            Some(&host.departure(Some(old.clone()))),
            &peer_id,
            Ended::WentQuiet,
        );
        assert!(is_member(&host, &peer_id), "its place is kept");
        assert!(host.is_away(&peer_id));
        assert!(
            !host.has_unaccounted_members(),
            "one known to be away must not freeze the host"
        );

        let second = join_layout(transport.clone(), host.ticket().clone())
            .await
            .expect("member comes back");
        let new = attached_connection(&host, &peer_id).await;
        assert!(!host.is_away(&peer_id));

        // The old connection can be given up on after the member is already back.
        for ended in [Ended::WentQuiet, Ended::Left] {
            disconnect_or_remove(
                &host.peers,
                Some(&host.departure(Some(old.clone()))),
                &peer_id,
                ended,
            );
            assert!(is_member(&host, &peer_id));
            assert!(!host.is_away(&peer_id));
            assert_eq!(host.connected_peers(), 1);
        }

        host.coordinator.lock().unwrap().away_grace = Duration::from_millis(100);
        disconnect_or_remove(
            &host.peers,
            Some(&host.departure(Some(new))),
            &peer_id,
            Ended::WentQuiet,
        );
        assert!(is_member(&host, &peer_id));
        for _ in 0..200 {
            if !is_member(&host, &peer_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !is_member(&host, &peer_id),
            "one that stays away is let go of"
        );
        drop((first, second));
        dispatcher.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_that_says_goodbye_is_removed_at_once() {
        let host = SharedLayoutHost::new(
            HostSession::from_transport(loopback_transport().await).expect("host session"),
            24,
            80,
        )
        .expect("shared host");
        let dispatcher = host
            .incoming_dispatcher(host.pane_server())
            .expect("dispatcher");
        let dispatcher = tokio::spawn(async move { dispatcher.accept_loop().await });
        let transport = loopback_transport().await;
        let peer_id = transport.endpoint_id().as_bytes().to_vec();
        let member = join_layout(transport.clone(), host.ticket().clone())
            .await
            .expect("member joins");
        attached_connection(&host, &peer_id).await;
        member.disconnect_control();
        for _ in 0..200 {
            if !is_member(&host, &peer_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!is_member(&host, &peer_id));
        dispatcher.abort();
    }

    /// A peer's close is a goodbye. A timeout is not, whoever reports it.
    #[test]
    fn only_a_close_from_the_peer_counts_as_leaving() {
        assert_eq!(
            Ended::from_close(Some(ConnectionError::TimedOut)),
            Some(Ended::WentQuiet)
        );
        assert_eq!(
            Ended::from_close(Some(ConnectionError::Reset)),
            Some(Ended::WentQuiet)
        );
        assert_eq!(Ended::from_close(None), None);
    }

    /// Issue #153: a guest's paste past the frame limit never arrived.
    #[test]
    fn a_long_paste_is_split_into_frames_the_host_accepts() {
        let paste: Vec<u8> = (0..MAX_INPUT_BYTES * 2 + 100)
            .map(|index| index as u8)
            .collect();
        let bodies = input_bodies(b"pane", 7, &paste);
        assert_eq!(bodies.len(), 3);
        let mut arrived = Vec::new();
        for body in bodies {
            let envelope = Envelope {
                version: PROTOCOL_VERSION,
                sender_peer_id: vec![1; 32],
                body: Some(body),
            };
            let frame = crate::protocol::encode_frame(&envelope).expect("a frame that fits");
            let Some(envelope::Body::Input(input)) =
                crate::protocol::decode_frame(&frame).expect("valid").body
            else {
                panic!("input");
            };
            assert_eq!(input.lease_epoch, 7);
            arrived.extend(input.data);
        }
        assert_eq!(arrived, paste);
    }

    #[test]
    fn admission_pins_a_verified_machine_identity() {
        let source = include_str!("session.rs");
        let admission = source
            .split_once("coordinator_guard.remember_admitted")
            .expect("admission")
            .1
            .split_once("admitted_peer_id = Some")
            .expect("end of admission")
            .0;
        assert!(
            admission.contains(".verified_for(&receipt.admitted_peer_id)"),
            "an admitted machine's id must be verified against its peer"
        );
        assert!(
            admission.contains("crate::pairing::pin_peers(&[crate::pairing::SeenMachine {"),
            "an admitted machine must be pinned immediately"
        );
    }

    /// The coordinator is usually the machine you are sitting at, so this is
    /// the common path and not an edge: it asks for a terminal on a droplet,
    /// the droplet refuses, and the answer is addressed to the coordinator's
    /// own peer id — which `peers` can never contain, because that map holds
    /// the machines that connected *to* here.
    ///
    /// It used to be handed to `send_to_peer` anyway and dropped without a
    /// word, so the refusal, the "that machine is asleep" and the "did not
    /// answer in time" were all written for a screen none of them reached.
    #[test]
    fn a_rejection_for_the_coordinator_itself_is_kept_rather_than_sent_nowhere() {
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let queue = OwnRejectQueue::default();
        let own = b"coordinator".to_vec();

        deliver_reject(
            &peers,
            &own,
            &queue,
            targeted_reject(own.clone(), 7, LayoutRejectReason::TargetRefused),
        );
        let kept = queue.lock().expect("queue").clone();
        assert_eq!(kept.len(), 1, "the coordinator keeps its own answer");
        assert_eq!(kept[0].request_id, 7);
        assert_eq!(kept[0].reason, LayoutRejectReason::TargetRefused as i32);

        // Anyone else's goes out over their control stream, and there is none
        // here, so the queue must not collect it: a member's rejection landing
        // in the coordinator's own inbox would be a notice about somebody
        // else's keypress.
        deliver_reject(
            &peers,
            &own,
            &queue,
            targeted_reject(b"member".to_vec(), 8, LayoutRejectReason::TargetRefused),
        );
        assert_eq!(queue.lock().expect("queue").len(), 1);
    }

    /// A peer that never drains cannot make the coordinator hold rejections
    /// without limit.
    #[test]
    fn the_kept_rejections_are_bounded() {
        let queue = OwnRejectQueue::default();
        for request_id in 0..64 {
            push_own_reject(
                &queue,
                LayoutReject {
                    request_id,
                    reason: LayoutRejectReason::TargetRefused as i32,
                },
            );
        }
        assert_eq!(queue.lock().expect("queue").len(), 16);
    }

    /// Issue #214: an idle pane was sent whole every five seconds for as long as it was idle.
    #[test]
    fn an_idle_screen_is_resent_less_and_less_often() {
        let mut waits = vec![super::SCREEN_RESYNC_INTERVAL];
        while waits.len() < 7 {
            waits.push(super::next_resync(waits[waits.len() - 1]));
        }
        let seconds = waits.iter().map(Duration::as_secs).collect::<Vec<_>>();
        assert_eq!(seconds, [5, 10, 20, 40, 60, 60, 60]);
    }

    #[test]
    fn a_subscriber_hanging_up_mid_serve_is_not_a_service_error() {
        use iroh::endpoint::ApplicationClose;

        let hung_up = || {
            ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: VarInt::from_u32(0),
                reason: Default::default(),
            })
        };
        let transport = |error| Err(SessionError::Transport(error));

        // Noticed while reading the guest's next frame, while opening the stream
        // for the next screen, or while writing one: one detach, three shapes.
        assert!(is_normal_peer_disconnect(&transport(
            TransportError::Stream(hung_up())
        )));
        assert!(is_normal_peer_disconnect(&transport(
            TransportError::Write(WriteError::ConnectionLost(hung_up()))
        )));
        assert!(is_normal_peer_disconnect(&transport(
            TransportError::Stream(ConnectionError::LocallyClosed)
        )));

        // A peer that closed with a code is saying something, and a connection
        // that timed out did not hang up at all.
        assert!(!is_normal_peer_disconnect(&transport(
            TransportError::Stream(ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: VarInt::from_u32(7),
                reason: Default::default(),
            }))
        )));
        assert!(!is_normal_peer_disconnect(&transport(
            TransportError::Stream(ConnectionError::TimedOut)
        )));
        assert!(!is_normal_peer_disconnect(&Ok(())));
    }

    struct FailingWriter;

    impl ControlFrameSink for FailingWriter {
        fn write_control<'a>(
            &'a mut self,
            _: &'a Envelope,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async { false })
        }
    }

    struct StalledWriter {
        started: Option<oneshot::Sender<()>>,
        release: Option<oneshot::Receiver<()>>,
    }

    impl ControlFrameSink for StalledWriter {
        fn write_control<'a>(
            &'a mut self,
            _: &'a Envelope,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async move {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                }
                match self.release.take() {
                    Some(release) => release.await.is_ok(),
                    None => true,
                }
            })
        }
    }

    struct RecordingWriter(mpsc::UnboundedSender<Envelope>);

    impl ControlFrameSink for RecordingWriter {
        fn write_control<'a>(
            &'a mut self,
            envelope: &'a Envelope,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            let sent = self.0.send(envelope.clone()).is_ok();
            Box::pin(async move { sent })
        }
    }

    fn commit(revision: u64) -> Envelope {
        coordinator_envelope(
            b"coordinator",
            envelope::Body::LayoutCommit(LayoutCommit {
                revision,
                state: None,
                entry: None,
            }),
        )
    }

    fn presence_envelope(pane_id: u64) -> Envelope {
        coordinator_envelope(
            b"coordinator",
            envelope::Body::PresenceRoster(PresenceRoster {
                entries: vec![Presence {
                    peer_id: b"member".to_vec(),
                    generation: pane_id,
                    tab_id: 1,
                    pane_id,
                    attached: true,
                }],
                session_name: String::new(),
            }),
        )
    }

    fn roster(generation: u64) -> Envelope {
        coordinator_envelope(
            b"coordinator",
            envelope::Body::AgentRoster(AgentRoster {
                host_peer_id: b"host".to_vec(),
                generation,
                entries: vec![AgentRosterEntry {
                    pane_id: 1,
                    process_pid: 0,
                    agent_kind: String::from("codex"),
                    cwd: String::from("/repo"),
                    state: AgentRosterState::Working as i32,
                    working_since_unix_ms: 0,
                    session_name: String::new(),
                    in_another_session: false,
                }],
            }),
        )
    }

    #[tokio::test]
    async fn failed_writer_removes_the_peer_and_aborts_its_reader() {
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let (mailbox, receivers) = ControlMailbox::new();
        let reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"slow".to_vec(),
            ControlPeer::new(mailbox.clone(), reader.abort_handle(), None),
        );
        let commit = coordinator_envelope(
            b"coordinator",
            envelope::Body::LayoutReject(LayoutReject {
                request_id: 9,
                reason: LayoutRejectReason::Stale as i32,
            }),
        );
        assert!(mailbox.enqueue_initial(commit), "initial frame queues");

        layout_peer_writer_task(
            FailingWriter,
            receivers,
            b"slow".to_vec(),
            peers.clone(),
            None,
        )
        .await;

        assert!(!peers.lock().unwrap().contains_key(b"slow".as_slice()));
        tokio::task::yield_now().await;
        assert!(reader.is_finished());
        assert!(!mailbox.enqueue_targeted(coordinator_envelope(
            b"coordinator",
            envelope::Body::LayoutReject(LayoutReject {
                request_id: 10,
                reason: LayoutRejectReason::Stale as i32,
            }),
        )));
    }

    #[tokio::test]
    async fn stalled_peer_coalesces_commits_while_a_healthy_peer_receives_the_latest() {
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let (slow_mailbox, slow_receivers) = ControlMailbox::new();
        let observed_slow_state = slow_receivers.state_rx.clone();
        let slow_reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"slow".to_vec(),
            ControlPeer::new(slow_mailbox, slow_reader.abort_handle(), None),
        );
        let (healthy_mailbox, healthy_receivers) = ControlMailbox::new();
        let healthy_reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"healthy".to_vec(),
            ControlPeer::new(healthy_mailbox, healthy_reader.abort_handle(), None),
        );
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        assert!(
            peers
                .lock()
                .unwrap()
                .get(b"slow".as_slice())
                .expect("slow peer")
                .mailbox
                .enqueue_initial(commit(1)),
            "slow initial"
        );
        assert!(
            peers
                .lock()
                .unwrap()
                .get(b"healthy".as_slice())
                .expect("healthy peer")
                .mailbox
                .enqueue_initial(commit(1)),
            "healthy initial"
        );
        let slow_task = tokio::spawn(layout_peer_writer_task(
            StalledWriter {
                started: Some(started_tx),
                release: Some(release_rx),
            },
            slow_receivers,
            b"slow".to_vec(),
            peers.clone(),
            None,
        ));
        let (healthy_tx, mut healthy_rx) = mpsc::unbounded_channel();
        let healthy_task = tokio::spawn(layout_peer_writer_task(
            RecordingWriter(healthy_tx),
            healthy_receivers,
            b"healthy".to_vec(),
            peers.clone(),
            None,
        ));

        broadcast_envelope(&peers, commit(2));
        started_rx
            .await
            .expect("slow writer begins its first commit");
        broadcast_envelope(&peers, commit(3));
        broadcast_envelope(&peers, commit(4));
        assert!(matches!(
            observed_slow_state
                .borrow()
                .as_ref()
                .map(|state| &state.envelope),
            Some(Envelope {
                body: Some(envelope::Body::LayoutCommit(LayoutCommit {
                    revision: 4,
                    ..
                })),
                ..
            })
        ));
        loop {
            let envelope = healthy_rx.recv().await.expect("healthy delivery");
            if matches!(
                envelope.body,
                Some(envelope::Body::LayoutCommit(LayoutCommit {
                    revision: 4,
                    ..
                }))
            ) {
                break;
            }
        }

        let _ = release_tx.send(());
        remove_control_peer(&peers, b"slow");
        remove_control_peer(&peers, b"healthy");
        slow_task.abort();
        healthy_task.abort();
    }

    #[tokio::test]
    async fn targeted_queue_overflow_closes_the_peer_before_it_can_keep_reading() {
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let (mailbox, receivers) = ControlMailbox::new();
        let reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"slow".to_vec(),
            ControlPeer::new(mailbox.clone(), reader.abort_handle(), None),
        );
        for request_id in 1..=TARGETED_CONTROL_QUEUE_CAPACITY {
            send_to_peer(
                &peers,
                b"slow",
                coordinator_envelope(
                    b"coordinator",
                    envelope::Body::LayoutReject(LayoutReject {
                        request_id: request_id as u64,
                        reason: LayoutRejectReason::Stale as i32,
                    }),
                ),
            );
        }
        assert!(peers.lock().unwrap().contains_key(b"slow".as_slice()));
        send_to_peer(
            &peers,
            b"slow",
            coordinator_envelope(
                b"coordinator",
                envelope::Body::LayoutReject(LayoutReject {
                    request_id: 99,
                    reason: LayoutRejectReason::Stale as i32,
                }),
            ),
        );

        assert!(!peers.lock().unwrap().contains_key(b"slow".as_slice()));
        tokio::task::yield_now().await;
        assert!(reader.is_finished());
        drop(receivers.targeted_rx);
        assert!(!mailbox.enqueue_targeted(coordinator_envelope(
            b"coordinator",
            envelope::Body::LayoutReject(LayoutReject {
                request_id: 100,
                reason: LayoutRejectReason::Stale as i32,
            }),
        )));
    }

    #[tokio::test]
    async fn initial_snapshot_is_first_when_a_commit_arrives_before_the_writer_starts() {
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let (mailbox, receivers) = ControlMailbox::new();
        let reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"member".to_vec(),
            ControlPeer::new(mailbox.clone(), reader.abort_handle(), None),
        );
        let snapshot = coordinator_envelope(
            b"coordinator",
            envelope::Body::SessionSnapshot(SessionSnapshot { state: None }),
        );
        assert!(
            mailbox.enqueue_initial(snapshot.clone()),
            "initial snapshot queues"
        );
        mailbox.publish_state(commit(2));
        let (recorded_tx, mut recorded_rx) = mpsc::unbounded_channel();
        let writer_task = tokio::spawn(layout_peer_writer_task(
            RecordingWriter(recorded_tx),
            receivers,
            b"member".to_vec(),
            peers.clone(),
            None,
        ));

        assert_eq!(recorded_rx.recv().await, Some(snapshot));
        assert!(matches!(
            recorded_rx.recv().await,
            Some(Envelope {
                body: Some(envelope::Body::LayoutCommit(LayoutCommit {
                    revision: 2,
                    ..
                })),
                ..
            })
        ));
        remove_control_peer(&peers, b"member");
        writer_task.abort();
    }

    #[tokio::test]
    async fn targeted_frame_precedes_later_coalesced_state_updates() {
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let (mailbox, receivers) = ControlMailbox::new();
        let reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"member".to_vec(),
            ControlPeer::new(mailbox.clone(), reader.abort_handle(), None),
        );
        assert!(mailbox.enqueue_initial(commit(1)), "initial frame queues");
        mailbox.publish_state(commit(2));
        let reject = coordinator_envelope(
            b"coordinator",
            envelope::Body::LayoutReject(LayoutReject {
                request_id: 7,
                reason: LayoutRejectReason::Stale as i32,
            }),
        );
        assert!(
            mailbox.enqueue_targeted(reject.clone()),
            "targeted frame queues"
        );
        mailbox.publish_state(commit(3));
        mailbox.publish_state(commit(4));
        let (recorded_tx, mut recorded_rx) = mpsc::unbounded_channel();
        let writer_task = tokio::spawn(layout_peer_writer_task(
            RecordingWriter(recorded_tx),
            receivers,
            b"member".to_vec(),
            peers.clone(),
            None,
        ));

        let _initial = recorded_rx.recv().await.expect("initial output");
        assert_eq!(recorded_rx.recv().await, Some(reject));
        assert!(matches!(
            recorded_rx.recv().await,
            Some(Envelope {
                body: Some(envelope::Body::LayoutCommit(LayoutCommit {
                    revision: 4,
                    ..
                })),
                ..
            })
        ));
        remove_control_peer(&peers, b"member");
        writer_task.abort();
    }

    #[tokio::test]
    async fn presence_watch_never_swallows_a_pending_commit_or_roster() {
        // Each latest-wins class owns its own slot. A presence burst is the cheapest way
        // to prove it: if presence shared the roster slot, the roster below would vanish
        // and, having no heartbeat of its own, presence would too.
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let (mailbox, receivers) = ControlMailbox::new();
        let reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"member".to_vec(),
            ControlPeer::new(mailbox.clone(), reader.abort_handle(), None),
        );
        assert!(mailbox.enqueue_initial(commit(1)), "initial frame queues");
        mailbox.publish_roster(roster(1));
        mailbox.publish_presence(presence_envelope(1));
        mailbox.publish_presence(presence_envelope(2));
        mailbox.publish_state(commit(2));

        let (recorded_tx, mut recorded_rx) = mpsc::unbounded_channel();
        let writer_task = tokio::spawn(layout_peer_writer_task(
            RecordingWriter(recorded_tx),
            receivers,
            b"member".to_vec(),
            peers.clone(),
            None,
        ));

        let _initial = recorded_rx.recv().await.expect("initial output");
        let mut saw_roster = false;
        let mut saw_commit = false;
        let mut presence_pane_id = None;
        for _ in 0..3 {
            match recorded_rx.recv().await.expect("coalesced update").body {
                Some(envelope::Body::AgentRoster(_)) => saw_roster = true,
                Some(envelope::Body::LayoutCommit(_)) => saw_commit = true,
                Some(envelope::Body::PresenceRoster(roster)) => {
                    presence_pane_id = roster.entries.first().map(|entry| entry.pane_id);
                }
                other => panic!("unexpected body {other:?}"),
            }
        }
        assert!(saw_roster, "an agent roster must survive a presence burst");
        assert!(saw_commit, "a layout commit must survive a presence burst");
        assert_eq!(
            presence_pane_id,
            Some(2),
            "only the newest presence is sent, and it carries the whole session"
        );
        remove_control_peer(&peers, b"member");
        writer_task.abort();
    }

    #[tokio::test]
    async fn roster_watch_does_not_replace_a_pending_layout_commit() {
        let peers = Arc::new(Mutex::new(BTreeMap::new()));
        let (mailbox, receivers) = ControlMailbox::new();
        let reader = tokio::spawn(std::future::pending::<()>());
        peers.lock().unwrap().insert(
            b"member".to_vec(),
            ControlPeer::new(mailbox.clone(), reader.abort_handle(), None),
        );
        assert!(mailbox.enqueue_initial(commit(1)), "initial frame queues");
        mailbox.publish_state(commit(2));
        mailbox.publish_roster(roster(1));
        mailbox.publish_state(commit(3));

        let (recorded_tx, mut recorded_rx) = mpsc::unbounded_channel();
        let writer_task = tokio::spawn(layout_peer_writer_task(
            RecordingWriter(recorded_tx),
            receivers,
            b"member".to_vec(),
            peers.clone(),
            None,
        ));

        assert!(matches!(
            recorded_rx.recv().await,
            Some(Envelope {
                body: Some(envelope::Body::LayoutCommit(LayoutCommit {
                    revision: 1,
                    ..
                })),
                ..
            })
        ));
        let first = recorded_rx.recv().await.expect("first coalesced update");
        let second = recorded_rx.recv().await.expect("second coalesced update");
        assert!(matches!(
            (first.body, second.body),
            (
                Some(envelope::Body::AgentRoster(_)),
                Some(envelope::Body::LayoutCommit(LayoutCommit {
                    revision: 3,
                    ..
                }))
            ) | (
                Some(envelope::Body::LayoutCommit(LayoutCommit {
                    revision: 3,
                    ..
                })),
                Some(envelope::Body::AgentRoster(_))
            )
        ));
        remove_control_peer(&peers, b"member");
        writer_task.abort();
    }

    #[tokio::test]
    async fn unexpected_service_failures_are_observable_but_rejections_are_suppressed() {
        let server = PaneServer::new(Transport::bind().await.expect("transport"), vec![1])
            .expect("pane server");
        let mut errors = server.subscribe_errors();
        let operational = Err(SessionError::Transport(TransportError::Closed));
        server.report_service_result(SessionServiceError::PaneConnection, &operational);
        assert_eq!(
            errors.recv().await.expect("operational failure"),
            SessionServiceError::PaneConnection
        );
        let rejected = Err(SessionError::UnauthenticatedPeer);
        server.report_service_result(SessionServiceError::PaneConnection, &rejected);
        assert!(
            timeout(Duration::from_millis(10), errors.recv())
                .await
                .is_err()
        );
        server.close().await;
    }
}
