//! Versioned, length-delimited messages for the future pane transport.

use prost::Message;
use std::{collections::HashSet, fmt};

pub const PROTOCOL_VERSION: u32 = 12;
pub const MAX_FRAME_BYTES: usize = 1_048_576;
pub const MAX_ENVELOPE_BYTES: usize = 1_048_560;
pub const MAX_PEER_ID_BYTES: usize = 64;
pub const MAX_SESSION_ID_BYTES: usize = 64;
pub const MAX_PANE_ID_BYTES: usize = 64;
pub const MAX_ENDPOINT_ADDR_BYTES: usize = 4096;
pub const MAX_INPUT_BYTES: usize = 8 * 1024;
pub const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;
pub const MAX_DELTA_BYTES: usize = 64 * 1024;
/// The widest and tallest a pane in a [`HistoryPage`] may be. A guest draws rows on a screen of
/// this size, so it is not left to whoever sent them.
pub const MAX_HISTORY_GRID: u32 = 4_096;
pub const MAX_AGENT_ROSTER_ENTRIES: usize = 32;
/// One presence entry per admittable member. Kept in step with `crate::layout::MAX_MEMBERS`
/// by a unit test rather than an import, so the wire limits stay readable in one place.
pub const MAX_PRESENCE_ENTRIES: usize = 8;
pub const MAX_AGENT_KIND_BYTES: usize = 32;
pub const MAX_AGENT_CWD_BYTES: usize = 512;
/// The longest invitation ticket accepted. Comfortably above a real one, and
/// small enough that a peer cannot make its neighbours parse a novel.
pub const MAX_FLEET_TICKET_BYTES: usize = 4096;
/// Cap on an agent's activity message.
///
/// Not a wire limit: the message never leaves the machine that produced it (see
/// `SharedLocalPane::agent_roster_entry`). It is a render limit — one overlay
/// line — and a bound on what a producer can make a node hold per pane.
pub const MAX_AGENT_MESSAGE_BYTES: usize = 256;
pub const MAX_LAYOUT_TITLE_BYTES: usize = 128;
pub const MAX_SESSION_NAME_BYTES: usize = 48;
/// Length of a BLAKE3 ledger hash.
pub const LEDGER_HASH_BYTES: usize = 32;
/// Length of an ed25519 signature, which is what every endpoint key produces.
pub const LEDGER_SIGNATURE_BYTES: usize = 64;
/// A ledger payload is one encoded request, so it is bounded by the largest of those
/// rather than by the frame.
pub const MAX_LEDGER_PAYLOAD_BYTES: usize = 4 * 1024;

#[derive(Debug)]
pub enum ProtocolError {
    FrameTooLarge {
        limit: usize,
        actual: usize,
    },
    MalformedLengthPrefix,
    TruncatedFrame {
        declared: usize,
        available: usize,
    },
    TrailingFrameBytes {
        declared: usize,
        actual: usize,
    },
    Encode(prost::EncodeError),
    Decode(prost::DecodeError),
    UnsupportedVersion(u32),
    MissingBody,
    EmptyField(&'static str),
    FieldTooLarge {
        field: &'static str,
        limit: usize,
        actual: usize,
    },
    InvalidLeaseEpoch(&'static str),
    InvalidScreenSequence(&'static str),
    InvalidLayout(&'static str),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { limit, actual } => {
                write!(formatter, "frame size {actual} exceeds limit {limit}")
            }
            Self::MalformedLengthPrefix => formatter.write_str("malformed frame length prefix"),
            Self::TruncatedFrame {
                declared,
                available,
            } => write!(
                formatter,
                "truncated frame declares {declared} payload bytes but has {available}"
            ),
            Self::TrailingFrameBytes { declared, actual } => write!(
                formatter,
                "frame declares {declared} payload bytes but has {actual}"
            ),
            Self::Encode(error) => write!(formatter, "failed to encode protocol frame: {error}"),
            Self::Decode(error) => write!(formatter, "failed to decode protocol frame: {error}"),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported protocol version {version}")
            }
            Self::MissingBody => formatter.write_str("protocol envelope is missing a body"),
            Self::EmptyField(field) => write!(formatter, "protocol field {field} is empty"),
            Self::FieldTooLarge {
                field,
                limit,
                actual,
            } => write!(
                formatter,
                "protocol field {field} size {actual} exceeds limit {limit}"
            ),
            Self::InvalidLeaseEpoch(field) => {
                write!(formatter, "protocol lease epoch {field} must be nonzero")
            }
            Self::InvalidScreenSequence(field) => {
                write!(formatter, "protocol screen sequence {field} is invalid")
            }
            Self::InvalidLayout(field) => {
                write!(formatter, "protocol layout field {field} is invalid")
            }
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Encode(error) => Some(error),
            Self::Decode(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Envelope {
    #[prost(uint32, tag = "1")]
    pub version: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub sender_peer_id: Vec<u8>,
    #[prost(
        oneof = "envelope::Body",
        tags = "10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32"
    )]
    pub body: Option<envelope::Body>,
}

pub mod envelope {
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum Body {
        #[prost(message, tag = "10")]
        Join(super::Join),
        #[prost(message, tag = "11")]
        Welcome(super::Welcome),
        #[prost(message, tag = "12")]
        Input(super::Input),
        #[prost(message, tag = "13")]
        TakeControl(super::TakeControl),
        #[prost(message, tag = "14")]
        ControlLease(super::ControlLease),
        #[prost(message, tag = "15")]
        Snapshot(super::Snapshot),
        #[prost(message, tag = "16")]
        Delta(super::Delta),
        #[prost(message, tag = "17")]
        SessionSnapshot(super::SessionSnapshot),
        #[prost(message, tag = "18")]
        LayoutRequest(super::LayoutRequest),
        #[prost(message, tag = "19")]
        PaneReservation(super::PaneReservation),
        #[prost(message, tag = "20")]
        PaneReady(super::PaneReady),
        #[prost(message, tag = "21")]
        LayoutCommit(super::LayoutCommit),
        #[prost(message, tag = "22")]
        LayoutReject(super::LayoutReject),
        #[prost(message, tag = "23")]
        PaneSubscribe(super::PaneSubscribe),
        #[prost(message, tag = "24")]
        PaneFailed(super::PaneFailed),
        #[prost(message, tag = "25")]
        ReleaseControl(super::ReleaseControl),
        #[prost(message, tag = "26")]
        AgentRoster(super::AgentRoster),
        #[prost(message, tag = "27")]
        Presence(super::Presence),
        #[prost(message, tag = "28")]
        PresenceRoster(super::PresenceRoster),
        #[prost(message, tag = "29")]
        FleetInvite(super::FleetInvite),
        #[prost(message, tag = "30")]
        DeclareKind(super::DeclareKind),
        #[prost(message, tag = "31")]
        HistoryRequest(super::HistoryRequest),
        #[prost(message, tag = "32")]
        HistoryPage(super::HistoryPage),
    }
}

/// "I started a session; come to it."
///
/// The message that makes a fleet a property of *you* rather than of the one
/// session pairing happened to record. A machine that has been paired keeps a
/// node in the home session for exactly this: it is the standing channel over
/// which your other machines can be told where you are now.
///
/// Nothing here is authority. The ticket is an invitation, and each machine
/// decides whether to accept it by asking its own pairing record whether the
/// sender is one of its own — the sender's peer id is authenticated by the
/// transport, so a guest in the session cannot pretend to be your laptop.
/// A member telling the coordinator what it turned out to be.
///
/// The kind is decided at node start, from a pairing record that is very often
/// written a minute later — `p2pmux pair` while a session is already open is
/// the ordinary way to add a machine. Without this the box goes on announcing
/// that it belongs to no fleet until it is restarted, and `pin_peers` refuses
/// to write a machine that has not said it is one into anybody's fleet.
///
/// Not authority about *whose* fleet, exactly like the kind on a `Join`: it
/// says only "I belong to some fleet", and every peer answers the ownership
/// question against its own pairing record. The coordinator takes it only as a
/// strengthening of `Unspecified` — see `LayoutState::update_member_kind` —
/// so it cannot be used to disown a member or to relabel one.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct DeclareKind {
    #[prost(enumeration = "MemberKind", tag = "1")]
    pub kind: i32,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct FleetInvite {
    /// The session to join, as a printable ticket.
    #[prost(string, tag = "1")]
    pub ticket: String,
    /// Who is inviting. Written by the coordinator from the authenticated peer
    /// that sent it, overwriting whatever the sender put here — a member only
    /// ever receives invitations relayed by the coordinator, and would
    /// otherwise have no way to tell whose they were.
    ///
    /// It is not authority either way: it decides which pairing record entry to
    /// look for, and the record is what decides.
    #[prost(bytes = "vec", tag = "2")]
    pub from_peer_id: Vec<u8>,
}

/// What is at the other end of a member: a machine, a person, or no answer.
///
/// Self-declared, and deliberately so. It answers "is there a human here",
/// which nobody but that peer can know and nobody can usefully lie about — a
/// person cannot become your machine by saying so, because ownership is decided
/// against your own pairing record and this marker can only ever narrow that
/// set.
///
/// The three-way split is what makes that narrowing safe. `Unspecified` is `0`,
/// so a peer built before this field existed, or one whose p2pmux started
/// before this box was paired, says nothing rather than being made to say
/// "person" — and a machine in your fleet that says nothing is still yours,
/// exactly as it was before this field existed. Only an explicit `Person`
/// takes ownership away, and only an explicit `Machine` lets a peer be adopted
/// into a fleet during pairing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum MemberKind {
    Unspecified = 0,
    Machine = 1,
    Person = 2,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Join {
    #[prost(bytes = "vec", tag = "1")]
    pub session_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub peer_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub endpoint_addr: Vec<u8>,
    #[prost(string, tag = "4")]
    pub display_name: String,
    #[prost(enumeration = "MemberKind", tag = "5")]
    pub member_kind: i32,
    /// This machine's own identity, which outlives the process behind
    /// `peer_id`. See [`crate::machine_id`].
    #[prost(bytes = "vec", tag = "6")]
    pub machine_id: Vec<u8>,
    /// A signature over `peer_id` by the key `machine_id` names. A member list
    /// keeps the machine id only where this checks out, so everything
    /// downstream reads a machine id as verified or absent and never has to
    /// ask again.
    #[prost(bytes = "vec", tag = "7")]
    pub machine_proof: Vec<u8>,
    /// The fleet's standing enrolment secret, when this machine was given one.
    ///
    /// Presented to the coordinator and nobody else — it rides the join
    /// handshake, which is inside the authenticated transport, and is never put
    /// in a member list or relayed. It says "the person who owns this fleet
    /// gave me this", and it is the whole of what makes an unattended VM
    /// admissible without a human holding a ten-minute window open.
    ///
    /// Empty on every ordinary join, which is what a peer that was never given
    /// one sends and what a revoked token amounts to.
    #[prost(string, tag = "8")]
    pub enrol_secret: String,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Welcome {
    #[prost(bytes = "vec", tag = "1")]
    pub session_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub admitted_peer_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub coordinator_peer_id: Vec<u8>,
    #[prost(string, tag = "4")]
    pub session_name: String,
    /// How many times this session has changed coordinator, `0` for the one that created it.
    ///
    /// A member joining mid-session has no ledger history to read the current epoch out of,
    /// so the welcome states it. Everything after that arrives as a
    /// [`LedgerEntryKind::CoordinatorChange`] entry.
    #[prost(uint64, tag = "5")]
    pub coordinator_epoch: u64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Input {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub lease_epoch: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct TakeControl {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub requester_peer_id: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub known_lease_epoch: u64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ReleaseControl {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ControlLease {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub controller_peer_id: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub lease_epoch: u64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Snapshot {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub host_peer_id: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub sequence: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub screen: Vec<u8>,
    #[prost(bool, tag = "5")]
    pub kitty_keyboard_active: bool,
    /// Whether this host answers a [`HistoryRequest`].
    ///
    /// Said here because a subscription always starts with a snapshot, and a guest from before
    /// this field skips it. A host from before it leaves it unset, and is never asked.
    #[prost(bool, tag = "6")]
    pub serves_history: bool,
}

/// Asks a pane's host for its scrollback, on a stream opened for one look back through it.
///
/// The host keeps the history as it was at the first request, for as long as the stream is open.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct HistoryRequest {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
    /// How many rows of scrollback to have sent on this stream in all, counting earlier pages.
    #[prost(uint64, tag = "2")]
    pub rows: u64,
}

/// Part of a pane's history. The first page ends with the pane's visible rows, and each page
/// after it holds the rows just before the last one's.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct HistoryPage {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
    /// Rows of scrollback the host has, whether or not they are ever asked for.
    #[prost(uint64, tag = "2")]
    pub total_rows: u64,
    #[prost(uint32, tag = "3")]
    pub grid_rows: u32,
    #[prost(uint32, tag = "4")]
    pub grid_cols: u32,
    /// Oldest first.
    #[prost(message, repeated, tag = "5")]
    pub rows: Vec<HistoryRow>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct HistoryRow {
    /// The bytes that draw the row, starting from default colours.
    #[prost(bytes = "vec", tag = "1")]
    pub bytes: Vec<u8>,
    #[prost(bool, tag = "2")]
    pub wrapped: bool,
    /// How wide the pane was when the row was written, left out when that is how wide it is now.
    #[prost(uint32, tag = "3")]
    pub cols: u32,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Delta {
    #[prost(bytes = "vec", tag = "1")]
    pub pane_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub host_peer_id: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub base_sequence: u64,
    #[prost(uint64, tag = "4")]
    pub sequence: u64,
    #[prost(bytes = "vec", tag = "5")]
    pub changes: Vec<u8>,
    #[prost(bool, tag = "6")]
    pub kitty_keyboard_active: bool,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct SessionSnapshot {
    #[prost(message, optional, tag = "1")]
    pub state: Option<LayoutState>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LayoutState {
    #[prost(uint64, tag = "1")]
    pub revision: u64,
    #[prost(message, repeated, tag = "2")]
    pub members: Vec<MemberDescriptor>,
    #[prost(message, repeated, tag = "3")]
    pub panes: Vec<PaneDescriptor>,
    #[prost(message, repeated, tag = "4")]
    pub tabs: Vec<TabDescriptor>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct MemberDescriptor {
    #[prost(bytes = "vec", tag = "1")]
    pub peer_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub endpoint_addr: Vec<u8>,
    #[prost(string, tag = "3")]
    pub display_name: String,
    /// Carried onward from the member's own [`Join`], never invented by the
    /// coordinator. A coordinator that dropped it would cost a machine of yours
    /// its marker, which is the harmless direction; it cannot mint one.
    #[prost(enumeration = "MemberKind", tag = "4")]
    pub member_kind: i32,
    /// As on [`Join`], and carried onward the same way. A coordinator cannot
    /// forge one: every reader checks the proof against the peer id itself.
    #[prost(bytes = "vec", tag = "5")]
    pub machine_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "6")]
    pub machine_proof: Vec<u8>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PaneDescriptor {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub host_peer_id: Vec<u8>,
    #[prost(uint32, tag = "3")]
    pub grid_rows: u32,
    #[prost(uint32, tag = "4")]
    pub grid_cols: u32,
    #[prost(string, optional, tag = "5")]
    pub title: Option<String>,
    #[prost(bool, tag = "6")]
    pub locked: bool,
    #[prost(bool, tag = "7")]
    pub exited: bool,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct TabDescriptor {
    #[prost(uint64, tag = "1")]
    pub tab_id: u64,
    #[prost(message, optional, tag = "2")]
    pub root: Option<LayoutNode>,
    #[prost(string, optional, tag = "3")]
    pub title: Option<String>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LayoutNode {
    #[prost(uint64, optional, tag = "1")]
    pub leaf_pane_id: Option<u64>,
    #[prost(message, optional, tag = "2")]
    pub split: Option<Box<LayoutSplit>>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LayoutSplit {
    #[prost(enumeration = "SplitAxis", optional, tag = "1")]
    pub axis: Option<i32>,
    #[prost(message, optional, tag = "2")]
    pub first: Option<LayoutNode>,
    #[prost(message, optional, tag = "3")]
    pub second: Option<LayoutNode>,
    #[prost(uint32, optional, tag = "4")]
    pub first_share_bps: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum SplitAxis {
    LeftRight = 0,
    TopBottom = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum NewPanePosition {
    First = 0,
    Second = 1,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LayoutRequest {
    #[prost(uint64, tag = "1")]
    pub request_id: u64,
    #[prost(uint64, tag = "2")]
    pub base_revision: u64,
    #[prost(message, optional, tag = "3")]
    pub create_pane: Option<CreatePane>,
    #[prost(message, optional, tag = "4")]
    pub delete_pane: Option<DeletePane>,
    #[prost(message, optional, tag = "5")]
    pub create_tab: Option<CreateTab>,
    #[prost(message, optional, tag = "6")]
    pub delete_tab: Option<DeleteTab>,
    #[prost(message, optional, tag = "7")]
    pub set_split_ratio: Option<SetSplitRatio>,
    #[prost(message, optional, tag = "8")]
    pub update_pane_grids: Option<UpdatePaneGrids>,
    #[prost(message, optional, tag = "9")]
    pub rename_pane: Option<RenamePane>,
    #[prost(message, optional, tag = "10")]
    pub rename_tab: Option<RenameTab>,
    #[prost(message, optional, tag = "11")]
    pub set_pane_lock: Option<SetPaneLock>,
    #[prost(message, optional, tag = "12")]
    pub mark_pane_exited: Option<MarkPaneExited>,
    /// The requester's signature over this request with its `author_signature` cleared.
    ///
    /// Carried into the ledger entry the coordinator seals, so the record of who asked for
    /// a change rests on the asker's own key rather than on the coordinator's word.
    #[prost(bytes = "vec", tag = "13")]
    pub author_signature: Vec<u8>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct MarkPaneExited {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct SetPaneLock {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
    #[prost(bool, tag = "2")]
    pub locked: bool,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RenamePane {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
    #[prost(string, tag = "2")]
    pub title: String,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RenameTab {
    #[prost(uint64, tag = "1")]
    pub tab_id: u64,
    #[prost(string, tag = "2")]
    pub title: String,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct CreatePane {
    #[prost(uint64, tag = "1")]
    pub target_pane_id: u64,
    #[prost(enumeration = "SplitAxis", optional, tag = "2")]
    pub axis: Option<i32>,
    #[prost(uint32, tag = "3")]
    pub grid_rows: u32,
    #[prost(uint32, tag = "4")]
    pub grid_cols: u32,
    #[prost(enumeration = "NewPanePosition", optional, tag = "5")]
    pub position: Option<i32>,
    /// Which machine's shell this pane runs. Empty means "the one asking",
    /// which is what every caller before this field meant and still means.
    #[prost(bytes = "vec", tag = "6")]
    pub target_peer_id: Vec<u8>,
    /// What to run in it instead of a login shell. Empty means a shell.
    ///
    /// Carried here rather than typed into the pane afterwards because the
    /// machine that hosts the pane is the one that decides whether it is
    /// allowed to run this, and it can only decide about something it was told.
    #[prost(string, repeated, tag = "7")]
    pub command: Vec<String>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct DeletePane {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct CreateTab {
    #[prost(uint32, tag = "1")]
    pub grid_rows: u32,
    #[prost(uint32, tag = "2")]
    pub grid_cols: u32,
    /// As on [`CreatePane`]: empty means the machine that asked.
    #[prost(bytes = "vec", tag = "3")]
    pub target_peer_id: Vec<u8>,
    #[prost(string, repeated, tag = "4")]
    pub command: Vec<String>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct DeleteTab {
    #[prost(uint64, tag = "1")]
    pub tab_id: u64,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct SetSplitRatio {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
    #[prost(enumeration = "SplitAxis", optional, tag = "2")]
    pub axis: Option<i32>,
    #[prost(uint32, tag = "3")]
    pub first_share_bps: u32,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PaneGrid {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
    #[prost(uint32, tag = "2")]
    pub grid_rows: u32,
    #[prost(uint32, tag = "3")]
    pub grid_cols: u32,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct UpdatePaneGrids {
    #[prost(message, repeated, tag = "1")]
    pub panes: Vec<PaneGrid>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PaneReservation {
    #[prost(uint64, tag = "1")]
    pub reservation_id: u64,
    #[prost(uint64, tag = "2")]
    pub pane_id: u64,
    #[prost(uint64, optional, tag = "3")]
    pub tab_id: Option<u64>,
    /// Which peer is being asked to spawn the pty. Empty when it is the peer
    /// that asked, which is every reservation before remote terminals existed.
    #[prost(bytes = "vec", tag = "4")]
    pub host_peer_id: Vec<u8>,
    /// Everything a peer that did *not* ask for this pane needs to serve it.
    ///
    /// The requester already knows all of it and remembers it locally. A target
    /// peer has never seen the request, so a reservation that only named a pane
    /// id would be an instruction it could not carry out.
    #[prost(uint32, tag = "5")]
    pub grid_rows: u32,
    #[prost(uint32, tag = "6")]
    pub grid_cols: u32,
    #[prost(uint64, tag = "7")]
    pub request_id: u64,
    #[prost(uint64, tag = "8")]
    pub base_revision: u64,
    #[prost(string, repeated, tag = "9")]
    pub command: Vec<String>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PaneReady {
    #[prost(uint64, tag = "1")]
    pub reservation_id: u64,
    #[prost(uint64, tag = "2")]
    pub base_revision: u64,
    #[prost(uint64, tag = "3")]
    pub request_id: u64,
    /// As on `LayoutRequest`: the reporter's signature over this message unsigned.
    #[prost(bytes = "vec", tag = "4")]
    pub author_signature: Vec<u8>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PaneFailed {
    #[prost(uint64, tag = "1")]
    pub reservation_id: u64,
    #[prost(uint64, tag = "2")]
    pub request_id: u64,
    #[prost(uint64, tag = "3")]
    pub base_revision: u64,
    /// Whether the machine declined rather than failed.
    ///
    /// A pty that would not spawn and an owner who said no are different
    /// answers to the person waiting: one is worth retrying and the other is
    /// worth asking about. Only the machine being asked can tell them apart.
    #[prost(bool, tag = "4")]
    pub refused: bool,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LayoutCommit {
    #[prost(uint64, tag = "1")]
    pub revision: u64,
    #[prost(message, optional, tag = "2")]
    pub state: Option<LayoutState>,
    /// The ledger entry this commit is the materialization of.
    ///
    /// `state` is a checkpoint -- convenient, and what every renderer actually draws --
    /// but the entry is the record. It says who asked for the change and chains to the one
    /// before it, so a member can tell that the history it was handed is the history that
    /// happened rather than whatever the relay felt like sending.
    #[prost(message, optional, tag = "3")]
    pub entry: Option<LedgerEntry>,
}

/// One link in a session's append-only layout ledger.
///
/// Entries are numbered from 1 with no gaps and each names the hash of its predecessor, so
/// a member that has been following along can detect a dropped, reordered or rewritten
/// entry rather than having to trust that none of that happened.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LedgerEntry {
    #[prost(uint64, tag = "1")]
    pub seq: u64,
    /// BLAKE3 of the previous entry, or 32 zero bytes at `seq` 1.
    #[prost(bytes = "vec", tag = "2")]
    pub prev_hash: Vec<u8>,
    /// The endpoint public key that asked for this change.
    #[prost(bytes = "vec", tag = "3")]
    pub author_peer_id: Vec<u8>,
    #[prost(enumeration = "LedgerEntryKind", tag = "4")]
    pub kind: i32,
    /// The authored message itself, encoded: a `LayoutRequest`, a `PaneReady`, or a
    /// `MembershipRecord` depending on `kind`.
    #[prost(bytes = "vec", tag = "5")]
    pub payload: Vec<u8>,
    /// The author's own signature over its request, empty when the coordinator is the
    /// author of a change nobody asked for (a member's connection dropping, say).
    #[prost(bytes = "vec", tag = "6")]
    pub author_signature: Vec<u8>,
    /// The coordinator's signature over this entry, which is what fixes its position.
    #[prost(bytes = "vec", tag = "7")]
    pub coordinator_signature: Vec<u8>,
    /// Which coordinator sealed this, counted from `0` for the one that created the session.
    ///
    /// Covered by the signed hash, so it cannot be edited in flight. Without it, an entry
    /// from a coordinator the receiver has not accepted fails as a bad signature, which is
    /// indistinguishable from tampering; with it, the receiver can say *stale epoch* and
    /// keep the two apart.
    #[prost(uint64, tag = "8")]
    pub coordinator_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum LedgerEntryKind {
    /// A member's `LayoutRequest` that the coordinator accepted.
    LayoutChange = 1,
    /// A member reporting that a reserved pane is live.
    PaneReady = 2,
    /// Somebody joining, leaving, or moving to a new address.
    Membership = 3,
    /// A new coordinator taking over the session, which every later entry is signed by.
    CoordinatorChange = 4,
}

/// The payload of a [`LedgerEntryKind::CoordinatorChange`] entry.
///
/// Authored by the successor on its own account: the coordinator it replaces is, by
/// definition, not there to ask. That is why nothing here is trusted on its face — a member
/// accepts the entry only once it has independently reached the same conclusion about who
/// should take over (see `crate::failover`), and this record is what it checks that
/// conclusion against.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct CoordinatorChangeRecord {
    /// The endpoint public key now sealing this session's ledger.
    #[prost(bytes = "vec", tag = "1")]
    pub coordinator_peer_id: Vec<u8>,
    /// Where to reach it, so a member can re-establish its control stream.
    #[prost(bytes = "vec", tag = "2")]
    pub endpoint_addr: Vec<u8>,
    /// The epoch this takeover opens, one past the epoch it replaces.
    #[prost(uint64, tag = "3")]
    pub epoch: u64,
    /// The coordinator whose departure caused this, for members reporting what happened.
    #[prost(bytes = "vec", tag = "4")]
    pub replaced_peer_id: Vec<u8>,
}

/// The payload of a [`LedgerEntryKind::Membership`] entry.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct MembershipRecord {
    #[prost(bytes = "vec", tag = "1")]
    pub peer_id: Vec<u8>,
    #[prost(enumeration = "MembershipEvent", tag = "2")]
    pub event: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum MembershipEvent {
    Joined = 1,
    Left = 2,
    EndpointChanged = 3,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LayoutReject {
    #[prost(uint64, tag = "1")]
    pub request_id: u64,
    #[prost(enumeration = "LayoutRejectReason", tag = "2")]
    pub reason: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum LayoutRejectReason {
    Stale = 1,
    NotHost = 2,
    Limit = 3,
    Malformed = 4,
    MixedTab = 5,
    UnknownId = 6,
    LastPaneOrTab = 7,
    ReservationFailure = 8,
    /// The host locked the session, so no new peer is admitted.
    ///
    /// Distinct from `Limit`: a full session may have room again later, a locked one is a
    /// deliberate refusal, and the joiner must be told which so it can say something true.
    Locked = 9,
    /// The host revoked this endpoint's place on the roster.
    ///
    /// Distinct from `Locked`: a lock is about the door and lifts for everyone at once,
    /// while a revocation names one public key and survives both an unlock and a reshared
    /// ticket. The joiner is told which so it does not sit there retrying.
    Revoked = 10,
    /// The request carried no usable signature from the peer that sent it.
    ///
    /// The connection is authentic -- QUIC saw to that -- but the ledger records authorship
    /// for readers who were never on it, and that needs the author's own signature.
    Unsigned = 11,
    /// The machine a pane was asked for is not in this session.
    ///
    /// Its own reason rather than `UnknownId`, because it is the one failure a
    /// user can act on: the machine is asleep, or has no p2pmux running, and
    /// the answer is to wake it rather than to try again.
    UnknownTarget = 12,
    /// The machine a pane was asked for refused to host it.
    ///
    /// The refusal is made on that machine, by whoever owns it. Distinct from
    /// `UnknownTarget` because the machine answered: it is awake, and it said
    /// no.
    TargetRefused = 13,
    /// A new tab would pass the tab limit.
    ///
    /// Accepted, never sent. A reason a peer does not know ends its connection,
    /// and no release up to 0.1.17 knows this one; `Limit` goes out instead and
    /// the peer that asked works out which limit it met.
    TabLimit = 14,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PaneSubscribe {
    #[prost(bytes = "vec", tag = "1")]
    pub session_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub peer_id: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub pane_id: u64,
}

/// Full hosted-agent replacement published by one pane host.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct AgentRoster {
    #[prost(bytes = "vec", tag = "1")]
    pub host_peer_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub generation: u64,
    #[prost(message, repeated, tag = "3")]
    pub entries: Vec<AgentRosterEntry>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct AgentRosterEntry {
    #[prost(uint64, tag = "1")]
    pub pane_id: u64,
    #[prost(string, tag = "2")]
    pub agent_kind: String,
    #[prost(string, tag = "3")]
    pub cwd: String,
    #[prost(enumeration = "AgentRosterState", tag = "4")]
    pub state: i32,
    /// `0` is the sentinel for non-working states (idle or done). A positive value is the Unix
    /// timestamp in milliseconds when the current working interval started.
    #[prost(uint64, tag = "5")]
    pub working_since_unix_ms: u64,
    /// The agent's own process, for an agent that is not in a pane.
    ///
    /// `pane_id` is `0` for those, because there is no pane — a bot under
    /// systemd, or something started in a stray tmux. This is what identifies
    /// the row instead, and what makes two daemons on one machine two rows.
    /// Zero for every pane-hosted agent, which is identified by its pane.
    #[prost(uint32, tag = "6")]
    pub process_pid: u32,
    /// The p2pmux session this agent's pane belongs to, when that session is
    /// not the one being reported to.
    ///
    /// Only ever set for a `pane_id == 0` entry, and only when the host machine
    /// found a p2pmux node above the agent's process. It is the difference
    /// between "there is another session on this machine called dakar, and this
    /// agent is in it" and the flat, wrong "running outside p2pmux" — which is
    /// what every one of these rows used to say, including on a machine whose
    /// only agents were in p2pmux panes the whole time.
    ///
    /// Empty for an agent genuinely outside p2pmux, which is the shape this
    /// field was added around and the one older peers will always send.
    ///
    /// Empty is also what a machine sends for a session it cannot *name* --
    /// see `in_another_session` below, which is the fact this one was standing
    /// in for and could not always carry.
    #[prost(string, tag = "7")]
    pub session_name: String,
    /// Whether the reporting machine found a p2pmux node above this agent's
    /// process that is not the node reporting it.
    ///
    /// `session_name` was doing this job and could only do half of it. A name
    /// comes from the session store, and a store belongs to a `HOME`: two
    /// sessions started on one machine under two different `HOME`s -- an ad-hoc
    /// probe script, a session started under `sudo`, anything with its own
    /// sandbox -- can see each other's processes and not each other's records.
    /// So the scan would find the node, correctly, have no name for it, and the
    /// row fell back to the flat, wrong `running outside p2pmux` for an agent
    /// sitting in a pane two windows over.
    ///
    /// This carries the half that does not depend on the store. False from an
    /// older peer, which is the same degradation as before it existed: the name
    /// still answers it whenever the name is there.
    #[prost(bool, tag = "8")]
    pub in_another_session: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum AgentRosterState {
    Idle = 0,
    Working = 1,
    Done = 2,
    /// The agent is blocked on a human: a permission prompt, an elicitation
    /// dialog, or a turn that ended by asking a question. Only a producer that
    /// hooks the agent can report this — no amount of output-timing inference
    /// distinguishes "waiting on you" from "waiting on the model".
    Pending = 3,
    /// The agent's turn failed.
    Error = 4,
    /// An agent is running in the pane and nothing has reported what it is
    /// doing — its hooks are not wired up, or none has fired yet.
    ///
    /// Numbered after `Error` because the earlier variants are already on the
    /// wire. A peer on an older build folds this to `Idle` through
    /// [`Self::from_wire`], which is the right degradation: quiet, not alarming.
    Unknown = 5,
}

impl AgentRosterState {
    /// Rank for aggregation and ordering: `Error > Pending > Working > Done >
    /// Idle`. Failures outrank everything so they never hide behind a spinner,
    /// and a blocked agent outranks a busy one because only the first needs a
    /// human.
    ///
    /// Severity is a method rather than the enum's own `Ord` because the
    /// discriminants are wire values that predate these variants and cannot be
    /// renumbered — `Working = 1` and `Done = 2` are already on the wire, so
    /// declaration order and severity order are permanently divorced.
    pub fn severity(self) -> u8 {
        match self {
            // Quieter than `Idle`: an idle agent is known to be doing nothing,
            // while this one is merely unreported, and guessing loudly about it
            // is what the inference path used to get wrong.
            Self::Unknown => 0,
            Self::Idle => 1,
            Self::Done => 2,
            Self::Working => 3,
            Self::Pending => 4,
            Self::Error => 5,
        }
    }

    /// States that are actively blocked on a human. Drives the overlay's
    /// needs-you badge. Distinct from [`Self::needs_attention`]: a finished
    /// agent is worth a glance, but it is not holding anyone up.
    pub fn needs_you(self) -> bool {
        matches!(self, Self::Pending | Self::Error)
    }

    /// States worth putting a human's eyes on, including a finished turn.
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Pending | Self::Error | Self::Done)
    }

    /// A turn that ended, either way.
    pub fn is_completion(self) -> bool {
        matches!(self, Self::Done | Self::Error)
    }
    /// Decode a wire state, folding anything this build does not recognize into
    /// `Idle`.
    ///
    /// A peer on a newer build may publish a state this binary has no variant
    /// for. Refusing it is not an option: `validate_agent_roster` runs inside
    /// `validate_envelope`, so a rejection fails `decode_frame`, and
    /// `FrameReader::read_next` turns that into a transport error that drops the
    /// whole peer stream. One unknown enum value would disconnect the session
    /// rather than dim one overlay row, so unknown states degrade to the
    /// quietest state instead.
    pub fn from_wire(raw: i32) -> Self {
        Self::try_from(raw).unwrap_or(Self::Idle)
    }
}

/// Where one member is looking, sent by that member to the coordinator.
///
/// This is deliberately the smallest thing that answers "where is everyone": the pane a
/// member has focused and whether they are attached at all. It carries no timestamp,
/// because nothing here decays -- the coordinator caches the latest one per member, so
/// there is no timer anywhere in the presence path.
///
/// Watching is not controlling. A member appears here the moment they focus a pane;
/// whether they may type into it is the control lease's business, and only the lease
/// paints the alert-colored border.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Presence {
    #[prost(bytes = "vec", tag = "1")]
    pub peer_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub generation: u64,
    /// The focused tab and pane. Both are `0` when `attached` is false: a detached node
    /// keeps its panes alive but its member is looking at nothing, and drawing them
    /// somewhere would be a ghost.
    #[prost(uint64, tag = "3")]
    pub tab_id: u64,
    #[prost(uint64, tag = "4")]
    pub pane_id: u64,
    #[prost(bool, tag = "5")]
    pub attached: bool,
}

/// Every member's presence at once, sent by the coordinator to everyone.
///
/// The full set rather than the one entry that changed, because a peer's outbound
/// presence slot keeps only the newest message while its writer catches up. One member's
/// update would otherwise overwrite another's and be lost for good -- the agent roster
/// survives the same coalescing only because it heartbeats every five seconds to repair
/// itself. Carrying everyone makes the newest message always the complete truth, which is
/// what lets presence cost nothing when nobody is moving.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PresenceRoster {
    #[prost(message, repeated, tag = "1")]
    pub entries: Vec<Presence>,
    /// The name the session is going by, so a rename reaches members already in it.
    ///
    /// A new envelope would be a message an older member does not know, and the
    /// control reader treats that as a broken coordinator and leaves the session.
    /// An extra field on a roster that member already accepts is ignored there
    /// and read here. Empty means this coordinator has no name to give, which is
    /// also what a roster from before this field decodes as — and what a member
    /// must not treat as a rename, because this slot keeps only the newest roster
    /// and an older empty one can arrive after the rename.
    #[prost(string, tag = "2")]
    pub session_name: String,
}

pub fn encode_frame(envelope: &Envelope) -> Result<Vec<u8>, ProtocolError> {
    validate_envelope(envelope)?;

    let payload_len = envelope.encoded_len();
    if payload_len > MAX_ENVELOPE_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            limit: MAX_ENVELOPE_BYTES,
            actual: payload_len,
        });
    }

    let frame_len = encoded_varint_len(payload_len as u64)
        .checked_add(payload_len)
        .ok_or(ProtocolError::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
            actual: payload_len,
        })?;
    if frame_len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
            actual: frame_len,
        });
    }

    let mut frame = Vec::with_capacity(frame_len);
    envelope
        .encode_length_delimited(&mut frame)
        .map_err(ProtocolError::Encode)?;
    if frame.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
            actual: frame.len(),
        });
    }

    Ok(frame)
}

pub fn decode_frame(frame: &[u8]) -> Result<Envelope, ProtocolError> {
    if frame.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
            actual: frame.len(),
        });
    }

    let (declared, prefix_len) = decode_length_prefix(frame)?;
    if declared > MAX_ENVELOPE_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            limit: MAX_ENVELOPE_BYTES,
            actual: declared,
        });
    }

    let frame_len = prefix_len
        .checked_add(declared)
        .ok_or(ProtocolError::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
            actual: declared,
        })?;
    let available = frame.len().saturating_sub(prefix_len);
    if frame.len() < frame_len {
        return Err(ProtocolError::TruncatedFrame {
            declared,
            available,
        });
    }
    if frame.len() > frame_len {
        return Err(ProtocolError::TrailingFrameBytes {
            declared,
            actual: available,
        });
    }

    let envelope =
        Envelope::decode(&frame[prefix_len..frame_len]).map_err(ProtocolError::Decode)?;
    validate_envelope(&envelope)?;
    Ok(envelope)
}

fn decode_length_prefix(frame: &[u8]) -> Result<(usize, usize), ProtocolError> {
    let mut value = 0_u64;

    for index in 0..10 {
        let byte = *frame
            .get(index)
            .ok_or(ProtocolError::MalformedLengthPrefix)?;
        let bits = u64::from(byte & 0x7f);
        if index == 9 && bits > 1 {
            return Err(ProtocolError::MalformedLengthPrefix);
        }
        value |= bits << (index * 7);
        if byte & 0x80 == 0 {
            let declared =
                usize::try_from(value).map_err(|_| ProtocolError::MalformedLengthPrefix)?;
            return Ok((declared, index + 1));
        }
    }

    Err(ProtocolError::MalformedLengthPrefix)
}

fn encoded_varint_len(mut value: u64) -> usize {
    let mut length = 1;
    while value >= 0x80 {
        value >>= 7;
        length += 1;
    }
    length
}

fn validate_envelope(envelope: &Envelope) -> Result<(), ProtocolError> {
    if envelope.version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(envelope.version));
    }
    validate_id(
        "envelope.sender_peer_id",
        &envelope.sender_peer_id,
        MAX_PEER_ID_BYTES,
    )?;

    let body = envelope.body.as_ref().ok_or(ProtocolError::MissingBody)?;
    match body {
        envelope::Body::Join(join) => {
            validate_id("join.session_id", &join.session_id, MAX_SESSION_ID_BYTES)?;
            validate_id("join.peer_id", &join.peer_id, MAX_PEER_ID_BYTES)?;
            validate_id(
                "join.endpoint_addr",
                &join.endpoint_addr,
                MAX_ENDPOINT_ADDR_BYTES,
            )?;
        }
        envelope::Body::Welcome(welcome) => {
            validate_id(
                "welcome.session_id",
                &welcome.session_id,
                MAX_SESSION_ID_BYTES,
            )?;
            validate_id(
                "welcome.admitted_peer_id",
                &welcome.admitted_peer_id,
                MAX_PEER_ID_BYTES,
            )?;
            validate_id(
                "welcome.coordinator_peer_id",
                &welcome.coordinator_peer_id,
                MAX_PEER_ID_BYTES,
            )?;
            validate_field_size(
                "welcome.session_name",
                welcome.session_name.len(),
                MAX_SESSION_NAME_BYTES,
            )?;
        }
        envelope::Body::Input(input) => {
            validate_id("input.pane_id", &input.pane_id, MAX_PANE_ID_BYTES)?;
            if input.lease_epoch == 0 {
                return Err(ProtocolError::InvalidLeaseEpoch("input.lease_epoch"));
            }
            validate_field_size("input.data", input.data.len(), MAX_INPUT_BYTES)?;
        }
        envelope::Body::TakeControl(take_control) => {
            validate_id(
                "take_control.pane_id",
                &take_control.pane_id,
                MAX_PANE_ID_BYTES,
            )?;
            validate_id(
                "take_control.requester_peer_id",
                &take_control.requester_peer_id,
                MAX_PEER_ID_BYTES,
            )?;
        }
        envelope::Body::ReleaseControl(release_control) => {
            validate_id(
                "release_control.pane_id",
                &release_control.pane_id,
                MAX_PANE_ID_BYTES,
            )?;
        }
        envelope::Body::ControlLease(control_lease) => {
            validate_id(
                "control_lease.pane_id",
                &control_lease.pane_id,
                MAX_PANE_ID_BYTES,
            )?;
            validate_field_size(
                "control_lease.controller_peer_id",
                control_lease.controller_peer_id.len(),
                MAX_PEER_ID_BYTES,
            )?;
            if control_lease.lease_epoch == 0 {
                return Err(ProtocolError::InvalidLeaseEpoch(
                    "control_lease.lease_epoch",
                ));
            }
        }
        envelope::Body::Snapshot(snapshot) => {
            validate_id("snapshot.pane_id", &snapshot.pane_id, MAX_PANE_ID_BYTES)?;
            validate_id(
                "snapshot.host_peer_id",
                &snapshot.host_peer_id,
                MAX_PEER_ID_BYTES,
            )?;
            if snapshot.sequence == 0 {
                return Err(ProtocolError::InvalidScreenSequence("snapshot.sequence"));
            }
            validate_field_size("snapshot.screen", snapshot.screen.len(), MAX_SNAPSHOT_BYTES)?;
        }
        envelope::Body::Delta(delta) => {
            validate_id("delta.pane_id", &delta.pane_id, MAX_PANE_ID_BYTES)?;
            validate_id("delta.host_peer_id", &delta.host_peer_id, MAX_PEER_ID_BYTES)?;
            if delta.base_sequence == 0 {
                return Err(ProtocolError::InvalidScreenSequence("delta.base_sequence"));
            }
            if delta.sequence <= delta.base_sequence {
                return Err(ProtocolError::InvalidScreenSequence("delta.sequence"));
            }
            validate_field_size("delta.changes", delta.changes.len(), MAX_DELTA_BYTES)?;
        }
        envelope::Body::SessionSnapshot(snapshot) => {
            validate_layout_state(
                snapshot
                    .state
                    .as_ref()
                    .ok_or(ProtocolError::InvalidLayout("session_snapshot.state"))?,
            )?;
        }
        envelope::Body::LayoutRequest(request) => validate_layout_request(request)?,
        envelope::Body::PaneReservation(reservation) => {
            validate_nonzero(
                "pane_reservation.reservation_id",
                reservation.reservation_id,
            )?;
            validate_nonzero("pane_reservation.pane_id", reservation.pane_id)?;
            if let Some(tab_id) = reservation.tab_id {
                validate_nonzero("pane_reservation.tab_id", tab_id)?;
            }
        }
        envelope::Body::PaneReady(ready) => {
            validate_nonzero("pane_ready.reservation_id", ready.reservation_id)?;
            validate_nonzero("pane_ready.base_revision", ready.base_revision)?;
            validate_nonzero("pane_ready.request_id", ready.request_id)?;
            validate_author_signature("pane_ready.author_signature", &ready.author_signature)?;
        }
        envelope::Body::PaneFailed(failed) => {
            validate_nonzero("pane_failed.reservation_id", failed.reservation_id)?;
            validate_nonzero("pane_failed.request_id", failed.request_id)?;
            validate_nonzero("pane_failed.base_revision", failed.base_revision)?;
        }
        envelope::Body::LayoutCommit(commit) => {
            validate_nonzero("layout_commit.revision", commit.revision)?;
            let state = commit
                .state
                .as_ref()
                .ok_or(ProtocolError::InvalidLayout("layout_commit.state"))?;
            validate_layout_state(state)?;
            if state.revision != commit.revision {
                return Err(ProtocolError::InvalidLayout("layout_commit.revision"));
            }
            let entry = commit
                .entry
                .as_ref()
                .ok_or(ProtocolError::InvalidLayout("layout_commit.entry"))?;
            validate_ledger_entry(entry)?;
        }
        envelope::Body::LayoutReject(reject) => {
            validate_nonzero("layout_reject.request_id", reject.request_id)?;
            LayoutRejectReason::try_from(reject.reason)
                .map_err(|_| ProtocolError::InvalidLayout("layout_reject.reason"))?;
        }
        envelope::Body::PaneSubscribe(subscribe) => {
            validate_id(
                "pane_subscribe.session_id",
                &subscribe.session_id,
                MAX_SESSION_ID_BYTES,
            )?;
            validate_id(
                "pane_subscribe.peer_id",
                &subscribe.peer_id,
                MAX_PEER_ID_BYTES,
            )?;
            validate_nonzero("pane_subscribe.pane_id", subscribe.pane_id)?;
        }
        envelope::Body::AgentRoster(roster) => validate_agent_roster(roster)?,
        envelope::Body::Presence(presence) => validate_presence(presence)?,
        envelope::Body::PresenceRoster(roster) => validate_presence_roster(roster)?,
        envelope::Body::FleetInvite(invite) => {
            // Bounded and non-empty, and nothing more: whether the ticket
            // parses is the receiving machine's business, and it will refuse
            // the invitation rather than the connection if it does not.
            validate_field_size(
                "fleet_invite.ticket",
                invite.ticket.len(),
                MAX_FLEET_TICKET_BYTES,
            )?;
            if invite.ticket.is_empty() {
                return Err(ProtocolError::InvalidLayout("fleet_invite.ticket"));
            }
        }
        // Nothing to bound: one enum field, and an unknown value is folded to
        // `Unspecified` by the reader rather than tearing the connection down —
        // the same rule agent states follow, and for the same reason.
        envelope::Body::DeclareKind(_) => {}
        envelope::Body::HistoryRequest(request) => {
            validate_id(
                "history_request.pane_id",
                &request.pane_id,
                MAX_PANE_ID_BYTES,
            )?;
        }
        // The rows are bounded by the frame that carries them.
        envelope::Body::HistoryPage(page) => {
            validate_id("history_page.pane_id", &page.pane_id, MAX_PANE_ID_BYTES)?;
            let side = 1..=MAX_HISTORY_GRID;
            if !side.contains(&page.grid_rows)
                || !side.contains(&page.grid_cols)
                || page.rows.iter().any(|row| row.cols > MAX_HISTORY_GRID)
            {
                return Err(ProtocolError::InvalidLayout("history_page.grid"));
            }
        }
    }

    Ok(())
}

fn validate_agent_roster(roster: &AgentRoster) -> Result<(), ProtocolError> {
    validate_id(
        "agent_roster.host_peer_id",
        &roster.host_peer_id,
        MAX_PEER_ID_BYTES,
    )?;
    if roster.entries.len() > MAX_AGENT_ROSTER_ENTRIES {
        return Err(ProtocolError::FieldTooLarge {
            field: "agent_roster.entries",
            limit: MAX_AGENT_ROSTER_ENTRIES,
            actual: roster.entries.len(),
        });
    }
    let mut identities = HashSet::new();
    for entry in &roster.entries {
        // One of the two, never both and never neither: a pane-hosted agent is
        // identified by its pane, and an agent running outside p2pmux by its
        // own process. An entry with both would be two claims about what it is,
        // and an entry with neither could not be told from any other.
        if (entry.pane_id == 0) == (entry.process_pid == 0) {
            return Err(ProtocolError::InvalidLayout("agent_roster.entry.pane_id"));
        }
        if !identities.insert((entry.pane_id, entry.process_pid)) {
            return Err(ProtocolError::InvalidLayout("agent_roster.entry.pane_id"));
        }
        validate_field_size(
            "agent_roster.entry.agent_kind",
            entry.agent_kind.len(),
            MAX_AGENT_KIND_BYTES,
        )?;
        if !is_agent_kind_token(&entry.agent_kind) {
            return Err(ProtocolError::InvalidLayout(
                "agent_roster.entry.agent_kind",
            ));
        }
        validate_field_size(
            "agent_roster.entry.cwd",
            entry.cwd.len(),
            MAX_AGENT_CWD_BYTES,
        )?;
        validate_field_size(
            "agent_roster.entry.session_name",
            entry.session_name.len(),
            MAX_SESSION_NAME_BYTES,
        )?;
        // `entry.state` is deliberately not checked against the known variants:
        // see `AgentRosterState::from_wire`. Readers fold an unknown state to
        // `Idle` instead of failing the frame.
    }
    Ok(())
}

/// Whether an agent kind is a well-formed slug: non-empty lowercase ASCII
/// letters, digits, and dashes.
///
/// This checks the shape rather than a closed set of known agents on purpose.
/// The shape check is what actually protects the overlay — it keeps control
/// characters, ANSI, and newlines out of a rendered cell — while a closed set
/// would additionally make every newly supported agent a connection-tearing
/// protocol break, for the same reason unknown states cannot be rejected.
fn is_agent_kind_token(kind: &str) -> bool {
    !kind.is_empty()
        && kind
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn validate_presence(presence: &Presence) -> Result<(), ProtocolError> {
    validate_id("presence.peer_id", &presence.peer_id, MAX_PEER_ID_BYTES)?;
    // A detached member reports no location at all, and an attached one is always
    // looking at some pane in some tab. Anything else is a half-built update.
    if presence.attached {
        validate_nonzero("presence.tab_id", presence.tab_id)?;
        validate_nonzero("presence.pane_id", presence.pane_id)?;
    } else if presence.tab_id != 0 || presence.pane_id != 0 {
        return Err(ProtocolError::InvalidLayout("presence.attached"));
    }
    Ok(())
}

fn validate_presence_roster(roster: &PresenceRoster) -> Result<(), ProtocolError> {
    validate_field_size(
        "presence_roster.session_name",
        roster.session_name.len(),
        MAX_SESSION_NAME_BYTES,
    )?;
    if roster.entries.len() > MAX_PRESENCE_ENTRIES {
        return Err(ProtocolError::FieldTooLarge {
            field: "presence_roster.entries",
            limit: MAX_PRESENCE_ENTRIES,
            actual: roster.entries.len(),
        });
    }
    let mut peer_ids = HashSet::new();
    for entry in &roster.entries {
        validate_presence(entry)?;
        if !peer_ids.insert(entry.peer_id.as_slice()) {
            return Err(ProtocolError::InvalidLayout(
                "presence_roster.entry.peer_id",
            ));
        }
    }
    Ok(())
}

fn validate_id(field: &'static str, bytes: &[u8], limit: usize) -> Result<(), ProtocolError> {
    if bytes.is_empty() {
        return Err(ProtocolError::EmptyField(field));
    }
    validate_field_size(field, bytes.len(), limit)
}

fn validate_nonzero(field: &'static str, value: u64) -> Result<(), ProtocolError> {
    if value == 0 {
        return Err(ProtocolError::InvalidLayout(field));
    }
    Ok(())
}

fn validate_grid(field: &'static str, rows: u32, cols: u32) -> Result<(), ProtocolError> {
    if rows == 0 || cols == 0 || rows > u32::from(u16::MAX) || cols > u32::from(u16::MAX) {
        return Err(ProtocolError::InvalidLayout(field));
    }
    Ok(())
}

fn validate_axis(field: &'static str, axis: Option<i32>) -> Result<(), ProtocolError> {
    let axis = axis.ok_or(ProtocolError::InvalidLayout(field))?;
    SplitAxis::try_from(axis).map_err(|_| ProtocolError::InvalidLayout(field))?;
    Ok(())
}

fn validate_pane_position(field: &'static str, position: Option<i32>) -> Result<(), ProtocolError> {
    if let Some(position) = position {
        NewPanePosition::try_from(position).map_err(|_| ProtocolError::InvalidLayout(field))?;
    }
    Ok(())
}

fn validate_ledger_entry(entry: &LedgerEntry) -> Result<(), ProtocolError> {
    validate_nonzero("ledger_entry.seq", entry.seq)?;
    if entry.prev_hash.len() != LEDGER_HASH_BYTES {
        return Err(ProtocolError::InvalidLayout("ledger_entry.prev_hash"));
    }
    validate_id(
        "ledger_entry.author_peer_id",
        &entry.author_peer_id,
        MAX_PEER_ID_BYTES,
    )?;
    LedgerEntryKind::try_from(entry.kind)
        .map_err(|_| ProtocolError::InvalidLayout("ledger_entry.kind"))?;
    validate_field_size(
        "ledger_entry.payload",
        entry.payload.len(),
        MAX_LEDGER_PAYLOAD_BYTES,
    )?;
    // The author's signature is optional -- a departure has no author to sign it -- but a
    // present one has to be the right size, and the coordinator always signs.
    if !entry.author_signature.is_empty() && entry.author_signature.len() != LEDGER_SIGNATURE_BYTES
    {
        return Err(ProtocolError::InvalidLayout(
            "ledger_entry.author_signature",
        ));
    }
    if entry.coordinator_signature.len() != LEDGER_SIGNATURE_BYTES {
        return Err(ProtocolError::InvalidLayout(
            "ledger_entry.coordinator_signature",
        ));
    }
    Ok(())
}

/// Framing only checks that a signature is the right shape. Whether it is *there*, and
/// whether it means anything, is the coordinator's business -- so a peer that forgets to
/// sign gets a `LayoutRejectReason::Unsigned` it can act on rather than a dropped
/// connection it cannot.
fn validate_author_signature(field: &'static str, signature: &[u8]) -> Result<(), ProtocolError> {
    if !signature.is_empty() && signature.len() != LEDGER_SIGNATURE_BYTES {
        return Err(ProtocolError::InvalidLayout(field));
    }
    Ok(())
}

fn validate_layout_request(request: &LayoutRequest) -> Result<(), ProtocolError> {
    validate_nonzero("layout_request.request_id", request.request_id)?;
    validate_nonzero("layout_request.base_revision", request.base_revision)?;
    validate_author_signature("layout_request.author_signature", &request.author_signature)?;

    let actions = usize::from(request.create_pane.is_some())
        + usize::from(request.delete_pane.is_some())
        + usize::from(request.create_tab.is_some())
        + usize::from(request.delete_tab.is_some())
        + usize::from(request.set_split_ratio.is_some())
        + usize::from(request.update_pane_grids.is_some())
        + usize::from(request.rename_pane.is_some())
        + usize::from(request.rename_tab.is_some())
        + usize::from(request.set_pane_lock.is_some())
        + usize::from(request.mark_pane_exited.is_some());
    if actions != 1 {
        return Err(ProtocolError::InvalidLayout("layout_request.action"));
    }

    if let Some(create_pane) = &request.create_pane {
        validate_nonzero(
            "layout_request.create_pane.target_pane_id",
            create_pane.target_pane_id,
        )?;
        validate_axis("layout_request.create_pane.axis", create_pane.axis)?;
        validate_pane_position("layout_request.create_pane.position", create_pane.position)?;
        validate_grid(
            "layout_request.create_pane.grid",
            create_pane.grid_rows,
            create_pane.grid_cols,
        )?;
    }
    if let Some(delete_pane) = &request.delete_pane {
        validate_nonzero("layout_request.delete_pane.pane_id", delete_pane.pane_id)?;
    }
    if let Some(create_tab) = &request.create_tab {
        validate_grid(
            "layout_request.create_tab.grid",
            create_tab.grid_rows,
            create_tab.grid_cols,
        )?;
    }
    if let Some(delete_tab) = &request.delete_tab {
        validate_nonzero("layout_request.delete_tab.tab_id", delete_tab.tab_id)?;
    }
    if let Some(ratio) = &request.set_split_ratio {
        validate_nonzero("layout_request.set_split_ratio.pane_id", ratio.pane_id)?;
        validate_axis("layout_request.set_split_ratio.axis", ratio.axis)?;
        if !(1..=9_999).contains(&ratio.first_share_bps) {
            return Err(ProtocolError::InvalidLayout(
                "layout_request.set_split_ratio.first_share_bps",
            ));
        }
    }
    if let Some(update) = &request.update_pane_grids {
        if update.panes.is_empty() {
            return Err(ProtocolError::InvalidLayout(
                "layout_request.update_pane_grids.panes",
            ));
        }
        let mut pane_ids = HashSet::with_capacity(update.panes.len());
        for pane in &update.panes {
            validate_nonzero("layout_request.update_pane_grids.pane_id", pane.pane_id)?;
            validate_grid(
                "layout_request.update_pane_grids.grid",
                pane.grid_rows,
                pane.grid_cols,
            )?;
            if !pane_ids.insert(pane.pane_id) {
                return Err(ProtocolError::InvalidLayout(
                    "layout_request.update_pane_grids.pane_id",
                ));
            }
        }
    }
    if let Some(rename) = &request.rename_pane {
        validate_nonzero("layout_request.rename_pane.pane_id", rename.pane_id)?;
        validate_field_size(
            "layout_request.rename_pane.title",
            rename.title.len(),
            MAX_LAYOUT_TITLE_BYTES,
        )?;
    }
    if let Some(rename) = &request.rename_tab {
        validate_nonzero("layout_request.rename_tab.tab_id", rename.tab_id)?;
        validate_field_size(
            "layout_request.rename_tab.title",
            rename.title.len(),
            MAX_LAYOUT_TITLE_BYTES,
        )?;
    }
    if let Some(lock) = &request.set_pane_lock {
        validate_nonzero("layout_request.set_pane_lock.pane_id", lock.pane_id)?;
    }
    if let Some(exited) = &request.mark_pane_exited {
        validate_nonzero("layout_request.mark_pane_exited.pane_id", exited.pane_id)?;
    }
    Ok(())
}

fn validate_layout_state(state: &LayoutState) -> Result<(), ProtocolError> {
    validate_nonzero("layout_state.revision", state.revision)?;
    if !(1..=8).contains(&state.members.len()) {
        return Err(ProtocolError::InvalidLayout("layout_state.members"));
    }
    if !(1..=72).contains(&state.panes.len()) {
        return Err(ProtocolError::InvalidLayout("layout_state.panes"));
    }
    if !(1..=9).contains(&state.tabs.len()) {
        return Err(ProtocolError::InvalidLayout("layout_state.tabs"));
    }

    let mut member_ids = HashSet::with_capacity(state.members.len());
    for member in &state.members {
        validate_id(
            "layout_state.member.peer_id",
            &member.peer_id,
            MAX_PEER_ID_BYTES,
        )?;
        validate_id(
            "layout_state.member.endpoint_addr",
            &member.endpoint_addr,
            MAX_ENDPOINT_ADDR_BYTES,
        )?;
        if !member_ids.insert(member.peer_id.as_slice()) {
            return Err(ProtocolError::InvalidLayout("layout_state.member.peer_id"));
        }
    }

    let mut pane_ids = HashSet::with_capacity(state.panes.len());
    for pane in &state.panes {
        validate_nonzero("layout_state.pane.pane_id", pane.pane_id)?;
        validate_id(
            "layout_state.pane.host_peer_id",
            &pane.host_peer_id,
            MAX_PEER_ID_BYTES,
        )?;
        validate_grid("layout_state.pane.grid", pane.grid_rows, pane.grid_cols)?;
        if let Some(title) = &pane.title {
            validate_field_size(
                "layout_state.pane.title",
                title.len(),
                MAX_LAYOUT_TITLE_BYTES,
            )?;
        }
        if !pane_ids.insert(pane.pane_id) {
            return Err(ProtocolError::InvalidLayout("layout_state.pane.pane_id"));
        }
        if !member_ids.contains(pane.host_peer_id.as_slice()) {
            return Err(ProtocolError::InvalidLayout(
                "layout_state.pane.host_peer_id",
            ));
        }
    }

    let mut tab_ids = HashSet::with_capacity(state.tabs.len());
    let mut leaf_pane_ids = HashSet::with_capacity(state.panes.len());
    for tab in &state.tabs {
        validate_nonzero("layout_state.tab.tab_id", tab.tab_id)?;
        if let Some(title) = &tab.title {
            validate_field_size(
                "layout_state.tab.title",
                title.len(),
                MAX_LAYOUT_TITLE_BYTES,
            )?;
        }
        if !tab_ids.insert(tab.tab_id) {
            return Err(ProtocolError::InvalidLayout("layout_state.tab.tab_id"));
        }
        let root = tab
            .root
            .as_ref()
            .ok_or(ProtocolError::InvalidLayout("layout_state.tab.root"))?;
        let mut leaves = 0;
        validate_layout_node(root, 0, &mut leaves, &mut leaf_pane_ids)?;
    }
    if leaf_pane_ids != pane_ids {
        return Err(ProtocolError::InvalidLayout("layout_state.panes"));
    }
    Ok(())
}

fn validate_layout_node(
    node: &LayoutNode,
    depth: usize,
    leaves: &mut usize,
    leaf_pane_ids: &mut HashSet<u64>,
) -> Result<(), ProtocolError> {
    if depth > 4 {
        return Err(ProtocolError::InvalidLayout("layout_state.node.depth"));
    }
    match (node.leaf_pane_id, node.split.as_ref()) {
        (Some(pane_id), None) => {
            validate_nonzero("layout_state.node.leaf_pane_id", pane_id)?;
            if !leaf_pane_ids.insert(pane_id) {
                return Err(ProtocolError::InvalidLayout(
                    "layout_state.node.leaf_pane_id",
                ));
            }
            *leaves += 1;
            if *leaves > 8 {
                return Err(ProtocolError::InvalidLayout("layout_state.node.leaves"));
            }
        }
        (None, Some(split)) => {
            validate_axis("layout_state.node.split.axis", split.axis)?;
            if let Some(first_share_bps) = split.first_share_bps
                && !(1..=9_999).contains(&first_share_bps)
            {
                return Err(ProtocolError::InvalidLayout(
                    "layout_state.node.split.first_share_bps",
                ));
            }
            let first = split.first.as_ref().ok_or(ProtocolError::InvalidLayout(
                "layout_state.node.split.first",
            ))?;
            let second = split.second.as_ref().ok_or(ProtocolError::InvalidLayout(
                "layout_state.node.split.second",
            ))?;
            validate_layout_node(first, depth + 1, leaves, leaf_pane_ids)?;
            validate_layout_node(second, depth + 1, leaves, leaf_pane_ids)?;
        }
        _ => return Err(ProtocolError::InvalidLayout("layout_state.node.kind")),
    }
    Ok(())
}

fn validate_field_size(
    field: &'static str,
    actual: usize,
    limit: usize,
) -> Result<(), ProtocolError> {
    if actual > limit {
        return Err(ProtocolError::FieldTooLarge {
            field,
            limit,
            actual,
        });
    }
    Ok(())
}
