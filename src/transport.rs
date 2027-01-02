//! Bounded Iroh endpoint operations for the p2pmux handshake transport.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use iroh::{
    Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr,
    endpoint::{
        ClosedStream, ConnectError, ConnectWithOptsError, ConnectingError, Connection,
        ConnectionError, Incoming, ReadError, ReadToEndError, RecvStream, SendStream, WriteError,
        presets,
    },
};
use serde::{Deserialize, Serialize};
use tokio::{task::JoinSet, time::timeout};

use crate::protocol::{Envelope, MAX_FRAME_BYTES, ProtocolError, decode_frame, encode_frame};

pub const ALPN: &[u8] = b"p2pmux/2";
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How often an unanswered dial is joined by another.
const REDIAL_INTERVAL: Duration = Duration::from_secs(3);

/// How often an observed connection is re-sampled for its selected path and RTT.
///
/// Iroh can also push path changes as they happen, but a status bar does not need that
/// resolution and polling keeps the observer free of borrows on the connection, which is
/// what lets it live in a plain spawned task.
const PATH_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Reported RTTs are rounded up to this many milliseconds. See `steady_rtt`.
const RTT_ROUNDING_MS: u64 = 5;

/// How long a peer may send nothing before the link stops being reported as good.
///
/// Each end sends a keepalive every five seconds and acknowledges the other's, so a healthy
/// link that is otherwise idle still delivers something well inside this.
pub const SILENT_AFTER: Duration = Duration::from_secs(8);

/// Which kind of network path a peer's traffic is actually taking right now.
///
/// This is the single most useful fact when an internet session misbehaves: it separates
/// "holepunching failed and we are bouncing off a relay in another country" from "the
/// path is fine and the problem is ours". Without it, every failure looks the same.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    /// A holepunched, peer-to-peer UDP path.
    Direct,
    /// Traffic is being forwarded by a relay server.
    Relayed,
    /// A custom transport, which p2pmux does not currently configure.
    Other,
}

impl PathKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Relayed => "relayed",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for PathKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// The live path to one remote peer.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PeerPath {
    /// The remote endpoint's public key, so a caller can match this to a roster entry.
    pub peer_id: Vec<u8>,
    pub kind: PathKind,
    /// Round-trip estimate for the selected path, absent until QUIC has measured one.
    pub rtt_ms: Option<u64>,
    /// Seconds since anything arrived from this peer, once that is long enough to doubt the
    /// link. The round trip above is then a memory, not a measurement.
    #[serde(default)]
    pub silent_secs: Option<u64>,
}

impl PeerPath {
    /// `direct 34ms`, or just `direct` before the first RTT estimate exists.
    ///
    /// A measured but sub-millisecond path reports `<1ms` rather than `0ms`: a loopback or
    /// same-LAN link really is that fast, and printing `0ms` reads as a broken measurement
    /// instead of a very good one.
    ///
    /// A peer that stopped answering reports only that: issue #154, `direct <1ms` stayed up
    /// for thirty seconds over a path that carried nothing.
    pub fn summary(&self) -> String {
        if let Some(silent) = self.silent_secs {
            return format!("no reply {silent}s");
        }
        match self.rtt_ms {
            Some(0) => format!("{} <1ms", self.kind),
            Some(rtt) => format!("{} {rtt}ms", self.kind),
            None => self.kind.to_string(),
        }
    }
}

/// One line describing the session's connectivity, or `None` when no peer is connected.
///
/// Reports the *worst* path rather than an average: one peer stuck on a relay is the
/// thing worth seeing, and averaging would hide it behind everybody else's direct links.
/// A peer that stopped answering is worst, then a relayed path; among equals, higher RTT wins.
pub fn link_summary(paths: &[PeerPath]) -> Option<String> {
    let worst = paths.iter().max_by_key(|path| {
        (
            path.silent_secs,
            u8::from(path.kind == PathKind::Relayed),
            path.rtt_ms.unwrap_or(0),
        )
    })?;
    Some(match paths.len() {
        1 => worst.summary(),
        count => format!("{} ×{count}", worst.summary()),
    })
}

/// One observation of a peer's path: which kind it is, and its round-trip estimate --
/// absent until QUIC has measured one.
type PathSample = (PathKind, Option<u64>);

/// The remote peer, and which of the connections to it this is.
type ConnectionKey = ([u8; 32], usize);

/// What is known about one connection: its last good sample, and when anything last arrived.
#[derive(Clone, Copy)]
struct Observed {
    sample: PathSample,
    heard: Instant,
}

/// Live per-peer path state, shared between the observer tasks and whoever renders it.
///
/// Kept per connection, because a peer has several -- one for control and one per pane -- and
/// one of them ending says nothing about the rest.
#[derive(Clone, Default)]
pub struct PathRegistry {
    entries: Arc<Mutex<BTreeMap<ConnectionKey, Observed>>>,
}

impl PathRegistry {
    fn record(&self, connection: ConnectionKey, observed: Observed) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(connection, observed);
        }
    }

    fn forget(&self, connection: &ConnectionKey) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(connection);
        }
    }

    /// Every peer with a live connection, ordered by peer id so the display is stable.
    pub fn snapshot(&self) -> Vec<PeerPath> {
        self.snapshot_at(Instant::now())
    }

    fn snapshot_at(&self, now: Instant) -> Vec<PeerPath> {
        let Ok(entries) = self.entries.lock() else {
            return Vec::new();
        };
        // The connection heard from last speaks for the peer.
        let mut peers = BTreeMap::<[u8; 32], Observed>::new();
        for ((peer, _), observed) in entries.iter() {
            peers
                .entry(*peer)
                .and_modify(|latest| {
                    if observed.heard > latest.heard {
                        *latest = *observed;
                    }
                })
                .or_insert(*observed);
        }
        peers
            .into_iter()
            .map(|(peer_id, observed)| {
                let silent = now.saturating_duration_since(observed.heard);
                PeerPath {
                    peer_id: peer_id.to_vec(),
                    kind: observed.sample.0,
                    rtt_ms: observed.sample.1,
                    silent_secs: (silent >= SILENT_AFTER).then_some(silent.as_secs()),
                }
            })
            .collect()
    }
}

/// Whether nobody answered, as opposed to somebody answering with a refusal.
fn worth_redialing(error: &ConnectError) -> bool {
    matches!(
        error,
        ConnectError::Connect {
            source: ConnectWithOptsError::NoAddress { .. },
            ..
        } | ConnectError::Connection {
            source: ConnectionError::TimedOut,
            ..
        }
    )
}

/// The selected path's kind and RTT, or `None` before any path has been selected.
fn sample_path(connection: &Connection) -> Option<PathSample> {
    let paths = connection.paths();
    let selected = paths.iter().find(|path| path.is_selected())?;
    let kind = match selected.remote_addr() {
        TransportAddr::Ip(_) => PathKind::Direct,
        TransportAddr::Relay(_) => PathKind::Relayed,
        _ => PathKind::Other,
    };
    // A zero RTT means QUIC has not measured one yet; reporting it as `0ms` would read
    // as a suspiciously perfect link rather than as missing data.
    let rtt = selected.rtt();
    let rtt_ms = (!rtt.is_zero()).then(|| rtt.as_millis().min(u128::from(u64::MAX)) as u64);
    Some((kind, rtt_ms))
}

/// The round trip to report, given the one reported last.
///
/// Rounded to 5ms because this value is republished to the client whenever it changes: raw
/// millisecond jitter would push an IPC message every sample for a number nobody reads that
/// precisely. And held while the measurement stays near it, or a link sitting on a rounding
/// boundary -- every loopback one, between `<1ms` and `5ms` -- repaints the tab bar forever.
fn steady_rtt(millis: u64, shown: Option<u64>) -> u64 {
    const SLACK_MS: u64 = 2;
    if let Some(shown) = shown
        && millis <= shown + SLACK_MS
        && millis + RTT_ROUNDING_MS + SLACK_MS > shown
    {
        return shown;
    }
    millis.div_ceil(RTT_ROUNDING_MS) * RTT_ROUNDING_MS
}

#[derive(Clone)]
pub struct Transport {
    endpoint: Endpoint,
    paths: PathRegistry,
}

#[derive(Debug)]
pub enum TransportError {
    Bind(iroh::endpoint::BindError),
    Connect(iroh::endpoint::ConnectError),
    Accept(ConnectingError),
    Stream(ConnectionError),
    Write(WriteError),
    Read(ReadToEndError),
    StreamRead(ReadError),
    Finish(ClosedStream),
    Protocol(ProtocolError),
    TruncatedStreamFrame,
    Closed,
    TimedOut(&'static str),
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bind(error) => write!(formatter, "failed to bind Iroh endpoint: {error}"),
            Self::Connect(error) => write!(formatter, "failed to connect Iroh endpoint: {error}"),
            Self::Accept(error) => write!(formatter, "failed to accept Iroh connection: {error}"),
            Self::Stream(error) => write!(formatter, "Iroh stream operation failed: {error}"),
            Self::Write(error) => write!(formatter, "Iroh stream write failed: {error}"),
            Self::Read(error) => write!(formatter, "Iroh stream read failed: {error}"),
            Self::StreamRead(error) => write!(formatter, "Iroh stream read failed: {error}"),
            Self::Finish(error) => write!(formatter, "Iroh stream finish failed: {error}"),
            Self::Protocol(error) => write!(formatter, "Iroh frame is invalid: {error}"),
            Self::TruncatedStreamFrame => {
                formatter.write_str("Iroh stream ended with a truncated frame")
            }
            Self::Closed => formatter.write_str("Iroh endpoint is closed"),
            Self::TimedOut(operation) => write!(formatter, "Iroh {operation} timed out"),
        }
    }
}

impl Error for TransportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Bind(error) => Some(error),
            Self::Connect(error) => Some(error),
            Self::Accept(error) => Some(error),
            Self::Stream(error) => Some(error),
            Self::Write(error) => Some(error),
            Self::Read(error) => Some(error),
            Self::StreamRead(error) => Some(error),
            Self::Finish(error) => Some(error),
            Self::Protocol(error) => Some(error),
            Self::Closed | Self::TimedOut(_) | Self::TruncatedStreamFrame => None,
        }
    }
}

/// Incremental reader for a long-lived sequence of validated protocol frames.
pub struct FrameReader {
    recv: RecvStream,
    pending: Vec<u8>,
}

/// Long-lived writer that owns exactly one QUIC send stream.
pub struct FrameWriter {
    send: SendStream,
}

impl Transport {
    pub async fn bind() -> Result<Self, TransportError> {
        let endpoint = Endpoint::builder(presets::N0)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .map_err(TransportError::Bind)?;
        Ok(Self::from_endpoint(endpoint))
    }

    pub fn from_endpoint(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            paths: PathRegistry::default(),
        }
    }

    /// Live path state for every peer this transport is currently connected to.
    pub fn paths(&self) -> Vec<PeerPath> {
        self.paths.snapshot()
    }

    /// Start reporting the selected path and RTT for one connection.
    ///
    /// Outbound connections are observed automatically by [`Transport::connect`]; an
    /// accepted connection has to be handed here explicitly, because it is produced by
    /// awaiting an [`Incoming`] rather than by this type.
    ///
    /// The observer stops and forgets the peer when the connection closes, so a stale
    /// `direct 20ms` can never outlive the link it described.
    pub fn observe(&self, connection: &Connection) {
        let key = (*connection.remote_id().as_bytes(), connection.stable_id());
        let registry = self.paths.clone();
        let connection = connection.clone();
        tokio::spawn(async move {
            let mut received = 0;
            let mut heard = Instant::now();
            let mut shown: Option<PathSample> = None;
            loop {
                let arrived = connection.stats().udp_rx.datagrams;
                if arrived != received {
                    received = arrived;
                    heard = Instant::now();
                }
                // A dead path is dropped before its connection is, and then there is nothing
                // to sample. The entry stays and goes silent rather than keeping a good face.
                if let Some((kind, rtt)) = sample_path(&connection) {
                    let before = shown
                        .filter(|shown| shown.0 == kind)
                        .and_then(|shown| shown.1);
                    shown = Some((kind, rtt.map(|millis| steady_rtt(millis, before))));
                }
                if let Some(sample) = shown {
                    registry.record(key, Observed { sample, heard });
                }
                tokio::select! {
                    _ = tokio::time::sleep(PATH_SAMPLE_INTERVAL) => {}
                    _ = connection.closed() => break,
                }
            }
            registry.forget(&key);
        });
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// This endpoint's signing key.
    ///
    /// The same key QUIC already proves ownership of on every connection, handed out so
    /// that what a peer says can be authenticated after the fact too -- a relayed ledger
    /// entry is read by members who were never on the connection that carried it.
    pub fn secret_key(&self) -> SecretKey {
        self.endpoint.secret_key().clone()
    }

    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    pub async fn wait_until_online(&self) -> bool {
        timeout(CONNECT_TIMEOUT, self.endpoint.online())
            .await
            .is_ok()
    }

    pub async fn accept_incoming(&self) -> Result<Incoming, TransportError> {
        self.accept_incoming_with_timeout(HANDSHAKE_TIMEOUT).await
    }

    pub async fn accept_incoming_with_timeout(
        &self,
        accept_timeout: Duration,
    ) -> Result<Incoming, TransportError> {
        timeout(accept_timeout, self.endpoint.accept())
            .await
            .map_err(|_| TransportError::TimedOut("incoming accept"))?
            .ok_or(TransportError::Closed)
    }

    pub async fn connect(&self, remote: EndpointAddr) -> Result<Connection, TransportError> {
        self.connect_with_timeout(remote, CONNECT_TIMEOUT).await
    }

    /// Dial until `remote` answers or the time is up.
    ///
    /// A dial looks the peer's address up once, when it starts. A session that began a moment
    /// ago has not published its address yet, so a single dial could wait out its thirty
    /// seconds on an answer that had been there since the second one (issue #166). Each new
    /// dial asks again, and the ones before it carry on, because one of them may be slow
    /// rather than lost.
    pub async fn connect_with_timeout(
        &self,
        remote: EndpointAddr,
        connect_timeout: Duration,
    ) -> Result<Connection, TransportError> {
        let mut dials = JoinSet::new();
        let mut redial = tokio::time::interval(REDIAL_INTERVAL);
        let mut unanswered = None;
        let answered = timeout(connect_timeout, async {
            loop {
                tokio::select! {
                    _ = redial.tick() => {
                        let endpoint = self.endpoint.clone();
                        let remote = remote.clone();
                        dials.spawn(async move { endpoint.connect(remote, ALPN).await });
                    }
                    Some(Ok(dialed)) = dials.join_next() => match dialed {
                        Err(error) if worth_redialing(&error) => unanswered = Some(error),
                        dialed => return dialed,
                    },
                }
            }
        })
        .await;
        let connection = match answered {
            Ok(dialed) => dialed.map_err(TransportError::Connect)?,
            Err(_) => {
                return Err(
                    unanswered.map_or(TransportError::TimedOut("connect"), TransportError::Connect)
                );
            }
        };
        self.observe(&connection);
        Ok(connection)
    }

    pub async fn accept_connection(&self) -> Result<Connection, TransportError> {
        let incoming = self.accept_incoming().await?;
        let connection = timeout(HANDSHAKE_TIMEOUT, incoming)
            .await
            .map_err(|_| TransportError::TimedOut("connection handshake"))?
            .map_err(TransportError::Accept)?;
        self.observe(&connection);
        Ok(connection)
    }

    pub async fn open_bi(
        &self,
        connection: &Connection,
    ) -> Result<(SendStream, RecvStream), TransportError> {
        timeout(HANDSHAKE_TIMEOUT, connection.open_bi())
            .await
            .map_err(|_| TransportError::TimedOut("open bi-stream"))?
            .map_err(TransportError::Stream)
    }

    pub async fn open_framed_bi(
        &self,
        connection: &Connection,
    ) -> Result<(FrameWriter, FrameReader), TransportError> {
        let (send, recv) = self.open_bi(connection).await?;
        Ok((FrameWriter { send }, FrameReader::new(recv)))
    }

    pub async fn accept_bi(
        &self,
        connection: &Connection,
    ) -> Result<(SendStream, RecvStream), TransportError> {
        timeout(HANDSHAKE_TIMEOUT, connection.accept_bi())
            .await
            .map_err(|_| TransportError::TimedOut("accept bi-stream"))?
            .map_err(TransportError::Stream)
    }

    pub async fn accept_framed_bi(
        &self,
        connection: &Connection,
    ) -> Result<(FrameWriter, FrameReader), TransportError> {
        let (send, recv) = self.accept_bi(connection).await?;
        Ok((FrameWriter { send }, FrameReader::new(recv)))
    }

    /// Accept a post-handshake control stream without imposing the handshake timeout while idle.
    pub async fn accept_framed_bi_when_ready(
        &self,
        connection: &Connection,
    ) -> Result<(FrameWriter, FrameReader), TransportError> {
        let (send, recv) = connection
            .accept_bi()
            .await
            .map_err(TransportError::Stream)?;
        Ok((FrameWriter { send }, FrameReader::new(recv)))
    }

    pub async fn write_frame(
        &self,
        send: &mut SendStream,
        envelope: &Envelope,
    ) -> Result<(), TransportError> {
        let frame = encode_frame(envelope).map_err(TransportError::Protocol)?;
        timeout(HANDSHAKE_TIMEOUT, send.write_all(&frame))
            .await
            .map_err(|_| TransportError::TimedOut("frame write"))?
            .map_err(TransportError::Write)?;
        send.finish().map_err(TransportError::Finish)
    }

    pub async fn read_frame(&self, recv: &mut RecvStream) -> Result<Envelope, TransportError> {
        let frame = timeout(HANDSHAKE_TIMEOUT, recv.read_to_end(MAX_FRAME_BYTES))
            .await
            .map_err(|_| TransportError::TimedOut("frame read"))?
            .map_err(TransportError::Read)?;
        decode_frame(&frame).map_err(TransportError::Protocol)
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }
}

impl FrameReader {
    fn new(recv: RecvStream) -> Self {
        Self {
            recv,
            pending: Vec::new(),
        }
    }

    pub async fn read_next(&mut self) -> Result<Option<Envelope>, TransportError> {
        loop {
            if let Some(frame_len) = complete_frame_len(&self.pending)? {
                let frame = self.pending.drain(..frame_len).collect::<Vec<_>>();
                return decode_frame(&frame)
                    .map(Some)
                    .map_err(TransportError::Protocol);
            }
            if self.pending.len() >= MAX_FRAME_BYTES {
                return Err(TransportError::Protocol(ProtocolError::FrameTooLarge {
                    limit: MAX_FRAME_BYTES,
                    actual: self.pending.len(),
                }));
            }
            let maximum = (MAX_FRAME_BYTES - self.pending.len()).min(16 * 1024);
            match self
                .recv
                .read_chunk(maximum)
                .await
                .map_err(TransportError::StreamRead)?
            {
                Some(chunk) => self.pending.extend_from_slice(&chunk),
                None if self.pending.is_empty() => return Ok(None),
                None => return Err(TransportError::TruncatedStreamFrame),
            }
        }
    }
}

impl FrameWriter {
    pub async fn write_next(&mut self, envelope: &Envelope) -> Result<(), TransportError> {
        let frame = encode_frame(envelope).map_err(TransportError::Protocol)?;
        timeout(HANDSHAKE_TIMEOUT, self.send.write_all(&frame))
            .await
            .map_err(|_| TransportError::TimedOut("frame write"))?
            .map_err(TransportError::Write)
    }

    /// Let everything else on this connection go first.
    pub fn yield_to_other_streams(&self) {
        let _ = self.send.set_priority(-1);
    }

    pub fn finish(mut self) -> Result<(), TransportError> {
        self.send.finish().map_err(TransportError::Finish)
    }
}

fn complete_frame_len(pending: &[u8]) -> Result<Option<usize>, TransportError> {
    let Some((declared, prefix_len)) = stream_length_prefix(pending)? else {
        return Ok(None);
    };
    if declared > crate::protocol::MAX_ENVELOPE_BYTES {
        return Err(TransportError::Protocol(ProtocolError::FrameTooLarge {
            limit: crate::protocol::MAX_ENVELOPE_BYTES,
            actual: declared,
        }));
    }
    let frame_len = prefix_len.checked_add(declared).ok_or_else(|| {
        TransportError::Protocol(ProtocolError::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
            actual: declared,
        })
    })?;
    if frame_len > MAX_FRAME_BYTES {
        return Err(TransportError::Protocol(ProtocolError::FrameTooLarge {
            limit: MAX_FRAME_BYTES,
            actual: frame_len,
        }));
    }
    Ok((pending.len() >= frame_len).then_some(frame_len))
}

fn stream_length_prefix(pending: &[u8]) -> Result<Option<(usize, usize)>, TransportError> {
    let mut value = 0_u64;
    for index in 0..10 {
        let Some(byte) = pending.get(index).copied() else {
            return Ok(None);
        };
        let bits = u64::from(byte & 0x7f);
        if index == 9 && bits > 1 {
            return Err(TransportError::Protocol(
                ProtocolError::MalformedLengthPrefix,
            ));
        }
        value |= bits << (index * 7);
        if byte & 0x80 == 0 {
            let declared = usize::try_from(value)
                .map_err(|_| TransportError::Protocol(ProtocolError::MalformedLengthPrefix))?;
            return Ok(Some((declared, index + 1)));
        }
    }
    Err(TransportError::Protocol(
        ProtocolError::MalformedLengthPrefix,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard_at(heard: Instant) -> Observed {
        Observed {
            sample: (PathKind::Direct, Some(0)),
            heard,
        }
    }

    /// Issue #154: the badge said `direct <1ms` for half a minute after the path died.
    #[test]
    fn a_peer_that_stopped_answering_is_not_reported_as_a_good_link() {
        let registry = PathRegistry::default();
        let start = Instant::now();
        registry.record(([1; 32], 1), heard_at(start));
        let label = |after| link_summary(&registry.snapshot_at(start + after)).unwrap();

        assert_eq!(label(Duration::from_secs(5)), "direct <1ms");
        assert_eq!(label(Duration::from_secs(12)), "no reply 12s");

        // A second connection to the same peer that still delivers speaks for it, and ending
        // the quiet one does not take the peer off the bar.
        registry.record(([1; 32], 2), heard_at(start + Duration::from_secs(11)));
        assert_eq!(label(Duration::from_secs(12)), "direct <1ms");
        registry.forget(&([1; 32], 1));
        assert_eq!(label(Duration::from_secs(12)), "direct <1ms");
        registry.forget(&([1; 32], 2));
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn a_silent_peer_outranks_a_slow_one() {
        let path = |kind, rtt, silent_secs| PeerPath {
            peer_id: Vec::new(),
            kind,
            rtt_ms: Some(rtt),
            silent_secs,
        };
        assert_eq!(
            link_summary(&[
                path(PathKind::Relayed, 300, None),
                path(PathKind::Direct, 5, Some(9)),
            ])
            .as_deref(),
            Some("no reply 9s ×2")
        );
    }

    #[test]
    fn a_round_trip_on_a_rounding_boundary_does_not_flicker() {
        let mut shown = None;
        let labels = [0, 1, 0, 2, 1, 0].map(|millis| {
            shown = Some(steady_rtt(millis, shown));
            shown.unwrap()
        });
        assert_eq!(labels, [0; 6]);
        assert_eq!(steady_rtt(7, Some(5)), 5);
        assert_eq!(steady_rtt(34, Some(5)), 35);
        assert_eq!(steady_rtt(2, Some(35)), 5);
        assert_eq!(steady_rtt(31, None), 35);
    }
}
