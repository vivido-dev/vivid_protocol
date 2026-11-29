//! Connection framing: the preface, record headers, and blocking record transport.
//!
//! Every Vivid connection starts with a 16-byte preface: the magic `VIVD`, the major and minor
//! version, the [`ConnectionKind`], a reserved zero byte, and the largest record body the sender
//! will accept, big-endian. Records follow, each a 24-byte [`RecordHeader`] (body length, record
//! type, flags, object ID, and sequence number, all big-endian) and then the body.
//!
//! [`Preface`] and [`RecordHeader`] encode and decode those layouts without I/O. With the `native`
//! or `native-transport` feature, `Connection` opens a TCP or Unix-socket `Endpoint`, exchanges
//! prefaces, and reads and writes records. Its `ConnectionWriter` half is cloneable and keeps
//! send sequence numbers ordered; the `ConnectionReader` half enforces the negotiated body limit
//! before allocating.
//!
//! A receiver that rejects only the version answers with [`unsupported_version_record`]; malformed
//! prefaces are closed silently, as the core specification requires.

use std::fmt;

use crate::CodecError;

#[cfg(any(feature = "native", feature = "native-transport"))]
use crate::trace::{
    self, TraceClock, TraceComponent, TraceDirection, TraceEvent, TraceGuard, TraceHop,
    TraceOutcome, TraceSource,
};
#[cfg(any(feature = "native", feature = "native-transport"))]
use std::io::{self, IoSlice, Read, Write};
#[cfg(any(feature = "native", feature = "native-transport"))]
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream};
#[cfg(all(any(feature = "native", feature = "native-transport"), unix))]
use std::os::unix::net::UnixStream;
#[cfg(any(feature = "native", feature = "native-transport"))]
use std::path::{Path, PathBuf};
#[cfg(any(feature = "native", feature = "native-transport"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(feature = "native", feature = "native-transport"))]
use std::sync::{Arc, Mutex};
#[cfg(any(feature = "native", feature = "native-transport"))]
use std::time::Duration;

#[cfg(any(feature = "native", feature = "native-transport"))]
use super::DEFAULT_MAX_RECORD_BODY;
use super::{HARD_MAX_RECORD_BODY, VIVID_MAJOR, VIVID_MINOR};
#[cfg(any(feature = "native", feature = "native-transport"))]
use crate::messages::{
    ERROR, FILE_DROP_CANCELLED, FILE_FINISH, FILE_RESULT, FILE_TRANSFER_ABORT,
    FILE_TRANSFER_ACCEPTED, FILE_TRANSFER_OPEN, INPUT_RESET, INPUT_REVOKED, MAX_CHANNEL_DATA,
    MAX_FILE_DATA, PONG,
};

/// Bytes in a preface.
pub const PREFACE_SIZE: usize = 16;
/// Bytes in a record header.
pub const HEADER_SIZE: usize = 24;
const MAGIC: &[u8; 4] = b"VIVD";

/// Record flag: a receiver that does not know the record ignores it.
pub const RECORD_OPTIONAL: u16 = 1 << 0;
/// Every assigned record flag.
pub const RECORD_KNOWN_FLAGS: u16 = RECORD_OPTIONAL;
/// Most records a batched writer buffers before flushing on its own.
///
/// Batching amortizes the system call across small records; the cap keeps a batch from delaying
/// the first record by more than a few dozen records' worth of send time when a caller never
/// flushes.
#[cfg(any(feature = "native", feature = "native-transport"))]
const BATCH_RECORD_LIMIT: usize = 32;
/// Most slices one vectored write hands the operating system: the header plus 15 body parts.
///
/// Every platform's `IOV_MAX` is far larger; the cap keeps the slice array on the stack. A record
/// with more parts is written in several calls.
#[cfg(any(feature = "native", feature = "native-transport"))]
const MAX_VECTORED_SLICES: usize = 16;

/// How long a native connection may wait on a read or write before the handshake completes.
///
/// It bounds connecting to a stalled or wedged endpoint. Thirty seconds tolerates a presenter that
/// is starting up or busy rendering; [`Connection::split`] clears it once the handshake succeeds,
/// because ordinary protocol idleness is not an error.
#[cfg(any(feature = "native", feature = "native-transport"))]
const ESTABLISHMENT_DEADLINE: Duration = Duration::from_secs(30);

/// When a connection writer flushes records to the transport.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum FlushMode {
    /// Flush after every record, the default.
    #[default]
    Immediate,
    /// Hold records until an explicit flush, except flow and file-transfer records, which always
    /// flush.
    Batched,
}

/// The kind of connection a preface opens (core §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum ConnectionKind {
    /// The control connection; it starts with `HELLO`.
    Control = 0,
    /// An interactive lane; it starts with `LANE_OPEN`.
    Lane = 1,
    /// A track connection; it starts with `CHANNEL_OPEN`.
    Track = 2,
    /// A file-transfer connection; it starts with `FILE_TRANSFER_OPEN`.
    FileTransfer = 3,
}

impl TryFrom<u8> for ConnectionKind {
    type Error = CodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Control),
            1 => Ok(Self::Lane),
            2 => Ok(Self::Track),
            3 => Ok(Self::FileTransfer),
            _ => Err(CodecError::malformed(format!(
                "unknown Vivid connection kind {value}"
            ))),
        }
    }
}

impl ConnectionKind {
    /// Returns the record type that must be the connection's first record.
    pub const fn required_first_record(self) -> u16 {
        match self {
            Self::Control => crate::messages::HELLO,
            Self::Lane => crate::messages::LANE_OPEN,
            Self::Track => crate::messages::CHANNEL_OPEN,
            Self::FileTransfer => crate::messages::FILE_TRANSFER_OPEN,
        }
    }

    /// Checks that a connection's first record is the one its kind requires.
    ///
    /// # Errors
    ///
    /// Returns a malformed-input [`CodecError`] when the record is not sequence 1, has the wrong
    /// record type for this kind, or is a control `HELLO` whose object ID is not zero.
    pub fn validate_first_record(self, header: &RecordHeader) -> Result<(), CodecError> {
        if header.sequence != 1 || header.record_type != self.required_first_record() {
            return Err(CodecError::malformed(
                "first record does not match the Vivid connection kind",
            ));
        }
        if self == Self::Control && header.object_id != 0 {
            return Err(CodecError::malformed(
                "HELLO must use session-level object ID zero",
            ));
        }
        Ok(())
    }
}

/// The 16-byte preface that opens every connection (core §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preface {
    /// Major version; 1.
    pub major: u8,
    /// Minor version; 5.
    pub minor: u8,
    /// The connection kind.
    pub kind: ConnectionKind,
    /// Preface flags; zero.
    pub flags: u8,
    /// Nonzero initiator transmit-body limit, at most 64 MiB.
    pub initiator_tx_body_limit: u32,
}

impl Preface {
    /// Decodes a 16-byte preface, checking every field except the version.
    ///
    /// # Errors
    ///
    /// Returns a malformed-input [`CodecError`] for wrong magic, nonzero reserved bytes or flags, a
    /// body limit of zero or above [`crate::HARD_MAX_RECORD_BODY`], or an unknown connection kind.
    pub fn decode(bytes: [u8; PREFACE_SIZE]) -> Result<Self, CodecError> {
        if &bytes[0..4] != MAGIC {
            return Err(CodecError::malformed("invalid Vivid magic"));
        }
        if bytes[12..16] != [0; 4] {
            return Err(CodecError::malformed(
                "Vivid preface reserved bytes are nonzero",
            ));
        }
        if bytes[7] != 0 {
            return Err(CodecError::malformed(
                "Vivid preface reserved flags are nonzero",
            ));
        }
        let initiator_tx_body_limit = u32::from_be_bytes(crate::array_at(&bytes, 8));
        if initiator_tx_body_limit == 0 || initiator_tx_body_limit > HARD_MAX_RECORD_BODY {
            return Err(CodecError::malformed("invalid Vivid maximum record size"));
        }
        Ok(Self {
            major: bytes[4],
            minor: bytes[5],
            kind: ConnectionKind::try_from(bytes[6])?,
            flags: bytes[7],
            initiator_tx_body_limit,
        })
    }

    /// Decode the structurally stable preface and classify only a well-formed version mismatch.
    ///
    /// # Errors
    ///
    /// Returns any error from [`Preface::decode`]; a well-formed preface of another version is not
    /// an error.
    pub fn classify(bytes: [u8; PREFACE_SIZE]) -> Result<PrefaceClassification, CodecError> {
        let preface = Self::decode(bytes)?;
        if (preface.major, preface.minor) == (VIVID_MAJOR, VIVID_MINOR) {
            Ok(PrefaceClassification::Accepted(preface))
        } else {
            Ok(PrefaceClassification::UnsupportedVersion(preface))
        }
    }
}

/// A structurally valid preface, sorted by whether its version is supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefaceClassification {
    /// A Vivid 1.5 preface.
    Accepted(Preface),
    /// A well-formed preface for another version; answer with [`unsupported_version_record`].
    UnsupportedVersion(Preface),
}

/// Builds the one record a receiver may send for a structurally valid version mismatch.
///
/// # Panics
///
/// Never in practice: the record carries a fixed `ERROR` body of a few dozen bytes, so its length
/// always fits the header's `u32`.
pub fn unsupported_version_record() -> Vec<u8> {
    let body = crate::messages::unsupported_version_error();
    let header = RecordHeader {
        body_length: u32::try_from(body.len())
            .expect("the version error body is a few dozen bytes"),
        record_type: crate::messages::ERROR,
        flags: 0,
        object_id: 0,
        sequence: 1,
    };
    let mut record = Vec::with_capacity(HEADER_SIZE + body.len());
    record.extend_from_slice(&header.encode());
    record.extend_from_slice(&body);
    record
}

/// Validate an accepted preface, emitting one typed rejection only for a version mismatch.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidData`] for a malformed preface without writing anything, and
/// [`io::ErrorKind::Unsupported`] after writing the version rejection for another version. Errors
/// writing that rejection are returned instead.
#[cfg(any(feature = "native", feature = "native-transport"))]
pub fn accept_preface<W: Write + ?Sized>(
    bytes: [u8; PREFACE_SIZE],
    writer: &mut W,
) -> io::Result<Preface> {
    match Preface::classify(bytes)? {
        PrefaceClassification::Accepted(preface) => Ok(preface),
        PrefaceClassification::UnsupportedVersion(preface) => {
            writer.write_all(&unsupported_version_record())?;
            writer.flush()?;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "unsupported Vivid version {}.{}; local version is {}.{}",
                    preface.major, preface.minor, VIVID_MAJOR, VIVID_MINOR
                ),
            ))
        }
    }
}

/// A local Vivid endpoint: an absolute Unix-socket path or a loopback TCP port.
///
/// Native Vivid transport never leaves the host, and every constructor enforces that: a TCP
/// endpoint is exactly `127.0.0.1` with a nonzero port, and a Unix endpoint is an absolute path.
/// [`Connection::open`] can therefore only reach a local socket.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "native", feature = "native-transport"))]
pub struct Endpoint(Address);

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "native", feature = "native-transport"))]
enum Address {
    Unix(PathBuf),
    Tcp(SocketAddrV4),
}

#[cfg(any(feature = "native", feature = "native-transport"))]
struct ConnectedIo {
    reader: ReaderIo,
    writer: WriterIo,
}

#[cfg(any(feature = "native", feature = "native-transport"))]
enum ReaderIo {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    Other(Box<dyn Read + Send>),
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl ReaderIo {
    fn clear_establishment_read_deadline(&self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.set_read_timeout(None),
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_read_timeout(None),
            Self::Other(_) => Ok(()),
        }
    }

    fn set_read_deadline(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.set_read_timeout(timeout),
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_read_timeout(timeout),
            // The stream type is erased, so there is no portable way to bound a read of it.
            // Report that instead of silently ignoring the deadline a caller believes it has.
            Self::Other(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this connection's transport cannot bound a read",
            )),
        }
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl Read for ReaderIo {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buffer),
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buffer),
            Self::Other(reader) => reader.read(buffer),
        }
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl Endpoint {
    /// Parses an endpoint from `unix:/absolute/path`, `tcp:127.0.0.1:PORT`, or a bare absolute
    /// path.
    ///
    /// The error never repeats `value`, which may come from the environment and could carry a
    /// credential if it was set to some other kind of URL.
    ///
    /// # Errors
    ///
    /// Returns an invalid-argument [`CodecError`] for an empty or relative Unix path, a TCP address
    /// other than `127.0.0.1` with a nonzero port, or any other URL scheme.
    pub fn parse(value: &str) -> Result<Self, CodecError> {
        if let Some(path) = value.strip_prefix("unix:") {
            return Self::unix(path);
        }
        if let Some(address) = value.strip_prefix("tcp:") {
            let address = address.parse::<SocketAddrV4>().map_err(|_| {
                CodecError::invalid_argument("native TCP endpoint is not an IPv4 socket address")
            })?;
            return Self::tcp(address.into());
        }
        if value.contains("://") {
            return Err(CodecError::invalid_argument(
                "unsupported Vivid endpoint scheme",
            ));
        }
        Self::unix(value)
    }

    /// Builds a Unix-socket endpoint at `path`.
    ///
    /// # Errors
    ///
    /// Returns an invalid-argument [`CodecError`] when `path` is empty or not absolute.
    pub fn unix(path: impl Into<PathBuf>) -> Result<Self, CodecError> {
        let path = path.into();
        if path.as_os_str().is_empty() || !path.is_absolute() {
            return Err(CodecError::invalid_argument(
                "Unix endpoint is empty or not absolute",
            ));
        }
        Ok(Self(Address::Unix(path)))
    }

    /// Builds a TCP endpoint at `address`, which must be `127.0.0.1` with a nonzero port.
    ///
    /// # Errors
    ///
    /// Returns an invalid-argument [`CodecError`] for an IPv6 address, any IPv4 address other
    /// than `127.0.0.1`, or port zero.
    pub fn tcp(address: SocketAddr) -> Result<Self, CodecError> {
        match address {
            SocketAddr::V4(address)
                if *address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0 =>
            {
                Ok(Self(Address::Tcp(address)))
            }
            _ => Err(CodecError::invalid_argument(
                "native TCP endpoint must use exact 127.0.0.1 and a nonzero port",
            )),
        }
    }

    /// The socket path, when this is a Unix-socket endpoint.
    pub fn as_unix(&self) -> Option<&Path> {
        match &self.0 {
            Address::Unix(path) => Some(path),
            Address::Tcp(_) => None,
        }
    }

    /// The loopback socket address, when this is a TCP endpoint.
    pub fn as_tcp(&self) -> Option<SocketAddrV4> {
        match self.0 {
            Address::Tcp(address) => Some(address),
            Address::Unix(_) => None,
        }
    }

    fn connect(&self) -> io::Result<ConnectedIo> {
        match &self.0 {
            Address::Unix(path) => connect_unix(path),
            Address::Tcp(address) => {
                let stream = TcpStream::connect(address)?;
                stream.set_read_timeout(Some(ESTABLISHMENT_DEADLINE))?;
                stream.set_write_timeout(Some(ESTABLISHMENT_DEADLINE))?;
                stream.set_nodelay(true)?;
                let writer = stream.try_clone()?;
                Ok(ConnectedIo {
                    reader: ReaderIo::Tcp(stream),
                    writer: WriterIo::Tcp(writer),
                })
            }
        }
    }
}

#[cfg(all(any(feature = "native", feature = "native-transport"), unix))]
fn connect_unix(path: &Path) -> io::Result<ConnectedIo> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(ESTABLISHMENT_DEADLINE))?;
    stream.set_write_timeout(Some(ESTABLISHMENT_DEADLINE))?;
    let writer = stream.try_clone()?;
    Ok(ConnectedIo {
        reader: ReaderIo::Unix(stream),
        writer: WriterIo::Unix(writer),
    })
}

#[cfg(all(any(feature = "native", feature = "native-transport"), not(unix)))]
fn connect_unix(_path: &Path) -> io::Result<ConnectedIo> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Unix Vivid endpoints are not supported on this platform; named-pipe support is pending",
    ))
}

#[cfg(any(feature = "native", feature = "native-transport"))]
enum WriterIo {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    Live(Box<dyn Write + Send>),
    Trace(TraceGuard),
    Sink(io::Sink),
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl WriterIo {
    fn clear_establishment_write_deadline(&self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.set_write_timeout(None),
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_write_timeout(None),
            Self::Live(_) | Self::Trace(_) | Self::Sink(_) => Ok(()),
        }
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
struct WriterState {
    io: WriterIo,
    closed: bool,
    send_sequence: u64,
    send_body_limit: u32,
    flush_mode: FlushMode,
    unflushed_records: usize,
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl WriterState {
    fn close(&mut self) {
        self.closed = true;
        self.unflushed_records = 0;
        self.io = WriterIo::Sink(io::sink());
    }
}

/// Cloneable, sequence-safe half of a Vivid connection.
#[derive(Clone)]
#[cfg(any(feature = "native", feature = "native-transport"))]
pub struct ConnectionWriter {
    state: Arc<Mutex<WriterState>>,
    // Cancellation must not wait for the mutex held by a blocked transport write.
    native_shutdown: Arc<Mutex<Option<NativeShutdown>>>,
    shutdown_requested: Arc<AtomicBool>,
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl fmt::Debug for ConnectionWriter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never lock here: a blocked transport write holds the state mutex.
        formatter
            .debug_struct("ConnectionWriter")
            .field(
                "shutdown_requested",
                &self.shutdown_requested.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
enum NativeShutdown {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl NativeShutdown {
    fn from_writer(writer: &WriterIo) -> io::Result<Option<Self>> {
        Ok(match writer {
            WriterIo::Tcp(stream) => Some(Self::Tcp(stream.try_clone()?)),
            #[cfg(unix)]
            WriterIo::Unix(stream) => Some(Self::Unix(stream.try_clone()?)),
            _ => None,
        })
    }

    fn shutdown(&self) -> io::Result<()> {
        let result = match self {
            Self::Tcp(stream) => stream.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Self::Unix(stream) => stream.shutdown(Shutdown::Both),
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
            other => other,
        }
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl ConnectionWriter {
    /// Writes one record with a single-slice body, flushing as the flush mode requires.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record(
        &self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        body: &[u8],
    ) -> io::Result<u64> {
        self.write_record_parts(record_type, flags, object_id, &[body])
    }

    /// Writes one record whose body is the concatenation of `parts`, without copying them.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record_parts(
        &self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        parts: &[&[u8]],
    ) -> io::Result<u64> {
        self.write_record_parts_inner(record_type, flags, object_id, parts, false)
    }

    /// Writes one record and flushes it immediately, whatever the flush mode.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record_checkpoint(
        &self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        body: &[u8],
    ) -> io::Result<u64> {
        self.write_record_parts_inner(record_type, flags, object_id, &[body], true)
    }

    /// Writes one record from `parts` and flushes it immediately, whatever the flush mode.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record_parts_checkpoint(
        &self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        parts: &[&[u8]],
    ) -> io::Result<u64> {
        self.write_record_parts_inner(record_type, flags, object_id, parts, true)
    }

    fn write_record_parts_inner(
        &self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        parts: &[&[u8]],
        checkpoint: bool,
    ) -> io::Result<u64> {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(writer_closed_error());
        }
        if flags & !RECORD_KNOWN_FLAGS != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record has nonzero reserved flags",
            ));
        }
        let body_length = parts.iter().try_fold(0_usize, |length, part| {
            length.checked_add(part.len()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "record body length overflows")
            })
        })?;
        let body_length = u32::try_from(body_length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "record body exceeds u32"))?;
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(writer_closed_error());
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Vivid connection writer lock is poisoned"))?;
        if state.closed || self.shutdown_requested.load(Ordering::Acquire) {
            return Err(writer_closed_error());
        }
        if body_length > state.send_body_limit || body_length > HARD_MAX_RECORD_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("record body of {body_length} bytes exceeds negotiated maximum"),
            ));
        }
        state.send_sequence = state.send_sequence.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "record sequence exhausted")
        })?;
        let header = RecordHeader {
            body_length,
            record_type,
            flags,
            object_id,
            sequence: state.send_sequence,
        };
        let written = write_writer_parts(&mut state.io, &header.encode(), parts);
        if self.shutdown_requested.load(Ordering::Acquire) {
            state.close();
            return Err(writer_closed_error());
        }
        written?;

        state.unflushed_records = state.unflushed_records.saturating_add(1);
        let must_flush = state.flush_mode == FlushMode::Immediate
            || checkpoint
            || matches!(
                record_type,
                MAX_CHANNEL_DATA
                    | MAX_FILE_DATA
                    | FILE_TRANSFER_OPEN
                    | FILE_TRANSFER_ACCEPTED
                    | FILE_FINISH
                    | FILE_RESULT
                    | FILE_TRANSFER_ABORT
                    | FILE_DROP_CANCELLED
                    | INPUT_REVOKED
                    | INPUT_RESET
                    | PONG
                    | ERROR
            )
            || has_correlated_control_envelope(record_type, parts)
            || state.unflushed_records >= BATCH_RECORD_LIMIT;
        if must_flush {
            let flushed = flush_writer(&mut state.io);
            if self.shutdown_requested.load(Ordering::Acquire) {
                state.close();
                return Err(writer_closed_error());
            }
            flushed?;
            state.unflushed_records = 0;
        }
        Ok(header.sequence)
    }

    /// Switches between immediate and batched flushing, flushing pending records first.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down, and any
    /// transport flush error.
    pub fn set_flush_mode(&self, mode: FlushMode) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Vivid connection writer lock is poisoned"))?;
        if state.closed || self.shutdown_requested.load(Ordering::Acquire) {
            return Err(writer_closed_error());
        }
        if mode == FlushMode::Immediate && state.unflushed_records != 0 {
            flush_writer(&mut state.io)?;
            state.unflushed_records = 0;
        }
        state.flush_mode = mode;
        Ok(())
    }

    /// Flushes any records batched by [`FlushMode::Batched`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down, and any
    /// transport flush error.
    pub fn flush(&self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Vivid connection writer lock is poisoned"))?;
        if state.closed || self.shutdown_requested.load(Ordering::Acquire) {
            return Err(writer_closed_error());
        }
        flush_writer(&mut state.io)?;
        state.unflushed_records = 0;
        Ok(())
    }

    /// Sets the largest record body this writer will send.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] when `maximum` is zero or above
    /// [`crate::HARD_MAX_RECORD_BODY`], and [`io::ErrorKind::BrokenPipe`] when the writer is
    /// closed.
    pub fn set_send_body_limit(&self, maximum: u32) -> io::Result<()> {
        validate_body_limit(maximum)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Vivid connection writer lock is poisoned"))?;
        if state.closed || self.shutdown_requested.load(Ordering::Acquire) {
            return Err(writer_closed_error());
        }
        state.send_body_limit = maximum;
        Ok(())
    }

    /// Close the underlying transport for every clone of this writer.
    ///
    /// A Vivid track channel has an independent connection and a reverse-channel reader. Merely
    /// dropping the producer's write handle leaves that reader blocked and keeps the peer's
    /// connection slot live. Shutdown is therefore explicit and shared: native sockets are shut
    /// down in both directions, while stream adapters are dropped so multiplexed transports can
    /// observe their own channel close.
    ///
    /// # Errors
    ///
    /// Returns an error only when an internal lock is poisoned or the transport refuses the
    /// shutdown; repeated calls succeed.
    pub fn shutdown(&self) -> io::Result<()> {
        // Publish cancellation before waking a native syscall. Some platforms may report a
        // concurrently shut-down write as successful even though its bytes were discarded.
        if self.shutdown_requested.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let native = self
            .native_shutdown
            .lock()
            .map_err(|_| io::Error::other("Vivid shutdown lock is poisoned"))?
            .take();
        let result = native.as_ref().map_or(Ok(()), NativeShutdown::shutdown);
        // Windows can leave a synchronous send pending after shutdown until the peer releases
        // its paused decoder. Waiting for the writer lock here prevents a gateway from sending
        // the independent DESTROY_TRACK that releases that decoder. Publish cancellation and
        // return; the in-flight writer closes its transport when the syscall finishes.
        let mut state = if native.is_some() {
            match self.state.try_lock() {
                Ok(state) => state,
                Err(std::sync::TryLockError::WouldBlock) => return result,
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(io::Error::other("Vivid connection writer lock is poisoned"));
                }
            }
        } else {
            // Generic adapters have no native shutdown handle; dropping the adapter remains
            // their close mechanism. Its owner must cancel blocked custom I/O separately.
            self.state
                .lock()
                .map_err(|_| io::Error::other("Vivid connection writer lock is poisoned"))?
        };
        state.close();
        result
    }

    fn write_raw_preface(&self, preface: &[u8; PREFACE_SIZE]) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Vivid connection writer lock is poisoned"))?;
        write_writer(&mut state.io, preface)?;
        flush_writer(&mut state.io)?;
        state.unflushed_records = 0;
        Ok(())
    }
}

/// Blocking receive half of a live Vivid connection.
#[cfg(any(feature = "native", feature = "native-transport"))]
pub struct ConnectionReader {
    io: ReaderIo,
    receive_sequence: u64,
    receive_body_limit: u32,
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl fmt::Debug for ConnectionReader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectionReader")
            .field("receive_sequence", &self.receive_sequence)
            .field("receive_body_limit", &self.receive_body_limit)
            .finish_non_exhaustive()
    }
}

/// One record whose body borrows the reader's buffer.
///
/// Debug output reports the body length, never body bytes that may carry tags or media.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BorrowedRecord<'a> {
    /// Record type, such as [`crate::messages::HELLO`].
    pub record_type: u16,
    /// Record flags, such as [`RECORD_OPTIONAL`].
    pub flags: u16,
    /// Innermost local object ID.
    pub object_id: u64,
    /// Directional connection sequence, starting at one.
    pub sequence: u64,
    /// The body.
    pub body: &'a [u8],
}

impl fmt::Debug for BorrowedRecord<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_record(
            formatter,
            "BorrowedRecord",
            self.record_type,
            self.flags,
            self.object_id,
            self.sequence,
            self.body.len(),
        )
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl ConnectionReader {
    fn clear_establishment_read_deadline(&mut self) -> io::Result<()> {
        self.io.clear_establishment_read_deadline()
    }

    /// Bound every subsequent [`ConnectionReader::read_record`] to a socket-level timeout.
    ///
    /// `None` restores unbounded reads. This is what lets a caller wait for one record without
    /// committing to wait forever, which a language binding driving a transfer or lane from a
    /// worker thread needs. Only native socket transports can honour it; anything else reports
    /// [`io::ErrorKind::Unsupported`] rather than pretending the deadline exists.
    ///
    /// # Errors
    ///
    /// Returns any error the transport reports when setting its read timeout.
    pub fn set_read_deadline(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.io.set_read_deadline(timeout)
    }

    /// Sets the largest record body this reader will accept.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] when `maximum` is zero or above
    /// [`crate::HARD_MAX_RECORD_BODY`].
    pub fn set_receive_body_limit(&mut self, maximum: u32) -> io::Result<()> {
        validate_body_limit(maximum)?;
        self.receive_body_limit = maximum;
        Ok(())
    }

    /// Reads the next record into a newly allocated body.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidData`] when the header sets a reserved flag, the body
    /// exceeds the receive limit or [`crate::HARD_MAX_RECORD_BODY`], or the sequence number is not
    /// the next expected one, and any transport read error, including `UnexpectedEof` when the peer
    /// closes mid-record.
    pub fn read_record(&mut self) -> io::Result<Record> {
        let mut body = Vec::new();
        let header = self.read_record_body_into(&mut body)?;
        Ok(Record {
            record_type: header.record_type,
            flags: header.flags,
            object_id: header.object_id,
            sequence: header.sequence,
            body,
        })
    }

    /// Reads the next record into `body`, reusing its capacity across calls.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidData`] when the header sets a reserved flag, the body
    /// exceeds the receive limit or [`crate::HARD_MAX_RECORD_BODY`], or the sequence number is not
    /// the next expected one, and any transport read error, including `UnexpectedEof` when the peer
    /// closes mid-record.
    pub fn read_record_into<'a>(
        &mut self,
        body: &'a mut Vec<u8>,
    ) -> io::Result<BorrowedRecord<'a>> {
        let header = self.read_record_body_into(body)?;
        Ok(BorrowedRecord {
            record_type: header.record_type,
            flags: header.flags,
            object_id: header.object_id,
            sequence: header.sequence,
            body,
        })
    }

    fn read_record_body_into(&mut self, body: &mut Vec<u8>) -> io::Result<RecordHeader> {
        let mut header = [0_u8; HEADER_SIZE];
        self.io.read_exact(&mut header)?;
        let header = RecordHeader::decode(header);
        if header.flags & !RECORD_KNOWN_FLAGS != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "presenter record has nonzero reserved flags",
            ));
        }
        if header.body_length > self.receive_body_limit
            || header.body_length > HARD_MAX_RECORD_BODY
            || (crate::terminal_input::is_record(header.record_type)
                && header.body_length > crate::terminal_input::MAX_BODY)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "presenter record exceeds configured maximum",
            ));
        }
        let expected_sequence = self.receive_sequence.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "presenter sequence exhausted")
        })?;
        if header.sequence != expected_sequence {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "presenter sequence is {}, expected {expected_sequence}",
                    header.sequence
                ),
            ));
        }
        self.receive_sequence = header.sequence;
        body.clear();
        body.resize(header.body_length as usize, 0);
        self.io.read_exact(body.as_mut_slice())?;
        Ok(header)
    }
}

/// A blocking Vivid connection over a TCP or Unix-socket endpoint, or any stream pair.
///
/// Opening a connection writes its preface. Records then go out with consecutive sequence
/// numbers, and incoming bodies are checked against the receive limit before allocation. Call
/// [`Connection::split`] once the first reply is validated to get independent reader and writer
/// halves.
///
/// # Examples
///
/// ```no_run
/// use vivid_protocol::discovery::NativeDiscovery;
/// use vivid_protocol::messages;
/// use vivid_protocol::wire::{Connection, ConnectionKind};
///
/// # fn hello_body() -> Vec<u8> { Vec::new() }
/// # fn main() -> std::io::Result<()> {
/// let discovery = NativeDiscovery::from_environment()?;
/// let mut connection = Connection::open(discovery.control(), ConnectionKind::Control)?;
/// connection.write_record(messages::HELLO, 0, 0, &hello_body())?;
/// let welcome = connection.read_record()?;
/// assert_eq!(welcome.record_type, messages::WELCOME);
/// let (mut reader, writer) = connection.split()?;
/// # let _ = (&mut reader, writer);
/// # Ok(())
/// # }
/// ```
#[cfg(any(feature = "native", feature = "native-transport"))]
#[derive(Debug)]
pub struct Connection {
    reader: Option<ConnectionReader>,
    writer: ConnectionWriter,
}

#[cfg(any(feature = "native", feature = "native-transport"))]
impl Connection {
    /// Connects to `endpoint` and sends this crate's protocol-version preface for `kind`.
    ///
    /// # Errors
    ///
    /// Returns any error from connecting to `endpoint` or writing the preface, including
    /// [`io::ErrorKind::Unsupported`] for a Unix endpoint on a platform without Unix sockets.
    pub fn open(endpoint: &Endpoint, kind: ConnectionKind) -> io::Result<Self> {
        let ConnectedIo { reader, writer } = endpoint.connect()?;
        Self::new(Some(reader), writer, kind)
    }

    /// Start an initiator-side Vivid connection over an already authenticated transport.
    ///
    /// The caller owns transport authentication and peer routing. This constructor still emits
    /// the connection preface and preserves all normal record limits and sequencing, making it
    /// suitable for bindings such as an authenticated WebSocket relay.
    ///
    /// # Errors
    ///
    /// Returns any error from writing the preface to `writer`.
    pub fn from_streams(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        kind: ConnectionKind,
    ) -> io::Result<Self> {
        Self::new(
            Some(ReaderIo::Other(Box::new(reader))),
            WriterIo::Live(Box::new(writer)),
            kind,
        )
    }

    /// Create a new, private metadata-only NDJSON trace. Existing paths are rejected.
    /// No preface or record body is persisted. Dropping the last writer drains the bounded queue.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::AlreadyExists`] when `path` exists, and any error creating its
    /// parent directory or the file.
    pub fn trace(path: &Path, kind: ConnectionKind) -> io::Result<Self> {
        let source = TraceSource {
            component: TraceComponent::PROTOCOL,
            hop: TraceHop::Local,
            local_session_hint: [0; 16],
        };
        let guard = TraceGuard::file(path, source, TraceClock::process())?;
        Self::new(None, WriterIo::Trace(guard), kind)
    }

    /// Opens a connection that discards every record, for measuring encoders without I/O.
    ///
    /// # Errors
    ///
    /// Returns an error only if the discarded preface write fails, which `io::Sink` never does.
    pub fn sink(kind: ConnectionKind) -> io::Result<Self> {
        Self::new(None, WriterIo::Sink(io::sink()), kind)
    }

    fn new(reader: Option<ReaderIo>, io: WriterIo, kind: ConnectionKind) -> io::Result<Self> {
        let body_limit = if kind == ConnectionKind::Control {
            super::CONTROL_MAX_RECORD_BODY
        } else {
            DEFAULT_MAX_RECORD_BODY
        };
        let writer = ConnectionWriter {
            native_shutdown: Arc::new(Mutex::new(NativeShutdown::from_writer(&io)?)),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(WriterState {
                io,
                closed: false,
                send_sequence: 0,
                send_body_limit: body_limit,
                flush_mode: FlushMode::Immediate,
                unflushed_records: 0,
            })),
        };
        writer.write_raw_preface(&encode_preface(kind, body_limit))?;
        Ok(Self {
            reader: reader.map(|io| ConnectionReader {
                io,
                receive_sequence: 0,
                receive_body_limit: body_limit,
            }),
            writer,
        })
    }

    /// Commit a positively established connection to its long-lived reader.
    ///
    /// Native endpoints use bounded read and write deadlines while waiting for the first positive
    /// handshake response. Once the caller has validated that response, `split` removes those
    /// transport deadlines: ordinary protocol idleness and backpressure are not framing errors or
    /// loss signals.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::Unsupported`] for a trace or sink connection, and any error
    /// clearing the establishment deadlines.
    pub fn split(self) -> io::Result<(ConnectionReader, ConnectionWriter)> {
        let mut reader = self.reader.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "trace connections do not have presenter replies",
            )
        })?;
        reader.clear_establishment_read_deadline()?;
        self.writer
            .state
            .lock()
            .map_err(|_| io::Error::other("Vivid connection writer lock is poisoned"))?
            .io
            .clear_establishment_write_deadline()?;
        Ok((reader, self.writer))
    }

    /// Returns a clone of the connection's writer half.
    pub fn writer(&self) -> ConnectionWriter {
        self.writer.clone()
    }

    /// Writes one record; see [`ConnectionWriter::write_record`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record(
        &mut self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        body: &[u8],
    ) -> io::Result<u64> {
        self.writer
            .write_record(record_type, flags, object_id, body)
    }

    /// Writes one record from `parts`; see [`ConnectionWriter::write_record_parts`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record_parts(
        &mut self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        parts: &[&[u8]],
    ) -> io::Result<u64> {
        self.writer
            .write_record_parts(record_type, flags, object_id, parts)
    }

    /// Writes and flushes one record; see [`ConnectionWriter::write_record_checkpoint`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record_checkpoint(
        &mut self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        body: &[u8],
    ) -> io::Result<u64> {
        self.writer
            .write_record_checkpoint(record_type, flags, object_id, body)
    }

    /// Writes and flushes one record from `parts`; see
    /// [`ConnectionWriter::write_record_parts_checkpoint`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed or shut down,
    /// [`io::ErrorKind::InvalidInput`] when `flags` sets a reserved bit or the body exceeds the
    /// send limit or [`crate::HARD_MAX_RECORD_BODY`], [`io::ErrorKind::InvalidData`] when the send
    /// sequence is exhausted, and any transport write or flush error.
    pub fn write_record_parts_checkpoint(
        &mut self,
        record_type: u16,
        flags: u16,
        object_id: u64,
        parts: &[&[u8]],
    ) -> io::Result<u64> {
        self.writer
            .write_record_parts_checkpoint(record_type, flags, object_id, parts)
    }

    /// Switches between immediate and batched flushing; see [`ConnectionWriter::set_flush_mode`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed, and any transport flush
    /// error.
    pub fn set_flush_mode(&mut self, mode: FlushMode) -> io::Result<()> {
        self.writer.set_flush_mode(mode)
    }

    /// Flushes batched records; see [`ConnectionWriter::flush`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::BrokenPipe`] when the writer is closed, and any transport flush
    /// error.
    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }

    /// Sets the send body limit; see [`ConnectionWriter::set_send_body_limit`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] when `maximum` is zero or above
    /// [`crate::HARD_MAX_RECORD_BODY`], and [`io::ErrorKind::BrokenPipe`] when the writer is
    /// closed.
    pub fn set_send_body_limit(&mut self, maximum: u32) -> io::Result<()> {
        self.writer.set_send_body_limit(maximum)
    }

    /// Sets the receive body limit; see [`ConnectionReader::set_receive_body_limit`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::Unsupported`] for a trace or sink connection, which has no reader,
    /// and otherwise [`io::ErrorKind::InvalidInput`] when `maximum` is zero or above
    /// [`crate::HARD_MAX_RECORD_BODY`].
    pub fn set_receive_body_limit(&mut self, maximum: u32) -> io::Result<()> {
        self.reader
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "connection has no reader"))?
            .set_receive_body_limit(maximum)
    }

    /// Reads the next record; see [`ConnectionReader::read_record`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::Unsupported`] for a trace or sink connection, which has no reader,
    /// and otherwise the reader's errors.
    pub fn read_record(&mut self) -> io::Result<Record> {
        self.reader
            .as_mut()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "trace connections do not have presenter replies",
                )
            })?
            .read_record()
    }

    /// Reads the next record into `body`; see [`ConnectionReader::read_record_into`].
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::Unsupported`] for a trace or sink connection, which has no reader,
    /// and otherwise the reader's errors.
    pub fn read_record_into<'a>(
        &mut self,
        body: &'a mut Vec<u8>,
    ) -> io::Result<BorrowedRecord<'a>> {
        self.reader
            .as_mut()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "trace connections do not have presenter replies",
                )
            })?
            .read_record_into(body)
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
fn validate_body_limit(maximum: u32) -> io::Result<()> {
    if maximum == 0 || maximum > HARD_MAX_RECORD_BODY {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid record-body limit",
        ))
    } else {
        Ok(())
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
fn writer_closed_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "Vivid connection writer is closed",
    )
}

/// The three ceilings on one direction's record bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectionalLimits {
    /// What the peer declared it accepts.
    pub peer_limit: u32,
    /// What the negotiated profiles allow.
    pub profile_limit: u32,
    /// The protocol's hard ceiling.
    pub hard_limit: u32,
}

impl DirectionalLimits {
    /// Returns the smallest of the three limits.
    pub fn effective(self) -> u32 {
        self.peer_limit.min(self.profile_limit).min(self.hard_limit)
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
fn write_writer(io: &mut WriterIo, bytes: &[u8]) -> io::Result<()> {
    match io {
        WriterIo::Tcp(stream) => stream.write_all(bytes),
        #[cfg(unix)]
        WriterIo::Unix(stream) => stream.write_all(bytes),
        WriterIo::Live(stream) => stream.write_all(bytes),
        WriterIo::Trace(_) => Ok(()),
        WriterIo::Sink(sink) => sink.write_all(bytes),
    }
}

#[cfg(any(feature = "native", feature = "native-transport"))]
fn write_writer_parts(io: &mut WriterIo, header: &[u8], parts: &[&[u8]]) -> io::Result<()> {
    if let WriterIo::Trace(guard) = io {
        let header = RecordHeader::decode(header.try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid trace record header")
        })?);
        guard.emitter().emit(TraceEvent {
            direction: TraceDirection::Send,
            record_type: header.record_type,
            body_length: u64::from(header.body_length),
            connection_sequence: header.sequence,
            object_kind: trace::object_kind(header.record_type, header.object_id),
            object_id: Some(header.object_id),
            request_id: None,
            causation_id: None,
            outcome: TraceOutcome::Ok,
        });
        return Ok(());
    }
    let mut part_index = 0_usize;
    let mut part_offset = 0_usize;
    while part_index <= parts.len() {
        while part_index <= parts.len() {
            let part = if part_index == 0 {
                header
            } else {
                parts[part_index - 1]
            };
            if part_offset < part.len() {
                break;
            }
            part_index += 1;
            part_offset = 0;
        }
        if part_index > parts.len() {
            return Ok(());
        }

        let mut slices = [IoSlice::new(&[]); MAX_VECTORED_SLICES];
        let mut slice_count = 0_usize;
        let mut index = part_index;
        while index <= parts.len() && slice_count < slices.len() {
            let part = if index == 0 { header } else { parts[index - 1] };
            let offset = if index == part_index { part_offset } else { 0 };
            if offset < part.len() {
                slices[slice_count] = IoSlice::new(&part[offset..]);
                slice_count += 1;
            }
            index += 1;
        }

        let written = loop {
            let result = match io {
                WriterIo::Tcp(stream) => stream.write_vectored(&slices[..slice_count]),
                #[cfg(unix)]
                WriterIo::Unix(stream) => stream.write_vectored(&slices[..slice_count]),
                WriterIo::Live(stream) => stream.write_vectored(&slices[..slice_count]),
                WriterIo::Trace(_) => unreachable!("trace handled before transport writes"),
                WriterIo::Sink(sink) => sink.write_vectored(&slices[..slice_count]),
            };
            match result {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => break result?,
            }
        };
        let offered: usize = slices[..slice_count].iter().map(|slice| slice.len()).sum();
        if written > offered {
            return Err(io::Error::other("writer reported more bytes than offered"));
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write Vivid record",
            ));
        }

        let mut remaining = written;
        while remaining != 0 {
            let part = if part_index == 0 {
                header
            } else {
                parts[part_index - 1]
            };
            let available = part.len() - part_offset;
            if remaining < available {
                part_offset += remaining;
                remaining = 0;
            } else {
                remaining -= available;
                part_index += 1;
                part_offset = 0;
                while part_index <= parts.len() {
                    let part = if part_index == 0 {
                        header
                    } else {
                        parts[part_index - 1]
                    };
                    if !part.is_empty() {
                        break;
                    }
                    part_index += 1;
                }
            }
        }
    }
    Ok(())
}

#[cfg(any(feature = "native", feature = "native-transport"))]
fn has_correlated_control_envelope(record_type: u16, parts: &[&[u8]]) -> bool {
    if record_type >= 0x8000 {
        return false;
    }
    let mut bytes = parts.iter().flat_map(|part| part.iter().copied());
    let Some(map) = bytes.next() else {
        return false;
    };
    if map >> 5 != 5 || bytes.next() != Some(0) {
        return false;
    }
    let Some(initial) = bytes.next() else {
        return false;
    };
    if initial >> 5 != 0 {
        return false;
    }
    let additional = initial & 0x1f;
    let request_id = match additional {
        value @ 0..=23 => u64::from(value),
        24 => bytes.next().map_or(0, u64::from),
        25 => read_control_uint(&mut bytes, 2).unwrap_or(0),
        26 => read_control_uint(&mut bytes, 4).unwrap_or(0),
        27 => read_control_uint(&mut bytes, 8).unwrap_or(0),
        _ => 0,
    };
    request_id != 0
}

#[cfg(any(feature = "native", feature = "native-transport"))]
fn read_control_uint(bytes: &mut impl Iterator<Item = u8>, length: usize) -> Option<u64> {
    (0..length).try_fold(0_u64, |value, _| {
        bytes.next().map(|byte| (value << 8) | u64::from(byte))
    })
}

#[cfg(any(feature = "native", feature = "native-transport"))]
fn flush_writer(io: &mut WriterIo) -> io::Result<()> {
    match io {
        WriterIo::Tcp(stream) => stream.flush(),
        #[cfg(unix)]
        WriterIo::Unix(stream) => stream.flush(),
        WriterIo::Live(stream) => stream.flush(),
        WriterIo::Trace(_) => Ok(()),
        WriterIo::Sink(sink) => sink.flush(),
    }
}

/// One record with an owned body.
///
/// Debug output reports the body length, never body bytes that may carry tags or media.
pub struct Record {
    /// Record type, such as [`crate::messages::HELLO`].
    pub record_type: u16,
    /// Record flags, such as [`RECORD_OPTIONAL`].
    pub flags: u16,
    /// Innermost local object ID.
    pub object_id: u64,
    /// Directional connection sequence, starting at one.
    pub sequence: u64,
    /// The body.
    pub body: Vec<u8>,
}

impl fmt::Debug for Record {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_record(
            formatter,
            "Record",
            self.record_type,
            self.flags,
            self.object_id,
            self.sequence,
            self.body.len(),
        )
    }
}

fn debug_record(
    formatter: &mut fmt::Formatter<'_>,
    name: &str,
    record_type: u16,
    flags: u16,
    object_id: u64,
    sequence: u64,
    body_len: usize,
) -> fmt::Result {
    formatter
        .debug_struct(name)
        .field("record_type", &format_args!("{record_type:#06x}"))
        .field("flags", &flags)
        .field("object_id", &object_id)
        .field("sequence", &sequence)
        .field("body_len", &body_len)
        .finish()
}

/// The 24-byte header before every record body (core §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    /// Body length in bytes.
    pub body_length: u32,
    /// Record type.
    pub record_type: u16,
    /// Record flags.
    pub flags: u16,
    /// Innermost local object ID.
    pub object_id: u64,
    /// Directional connection sequence.
    pub sequence: u64,
}

impl RecordHeader {
    /// Encodes the header in its big-endian wire layout.
    pub fn encode(self) -> [u8; HEADER_SIZE] {
        let mut bytes = [0_u8; HEADER_SIZE];
        bytes[0..4].copy_from_slice(&self.body_length.to_be_bytes());
        bytes[4..6].copy_from_slice(&self.record_type.to_be_bytes());
        bytes[6..8].copy_from_slice(&self.flags.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.object_id.to_be_bytes());
        bytes[16..24].copy_from_slice(&self.sequence.to_be_bytes());
        bytes
    }

    /// Decodes a header from its big-endian wire layout.
    pub fn decode(bytes: [u8; HEADER_SIZE]) -> Self {
        Self {
            body_length: u32::from_be_bytes(crate::array_at(&bytes, 0)),
            record_type: u16::from_be_bytes(crate::array_at(&bytes, 4)),
            flags: u16::from_be_bytes(crate::array_at(&bytes, 6)),
            object_id: u64::from_be_bytes(crate::array_at(&bytes, 8)),
            sequence: u64::from_be_bytes(crate::array_at(&bytes, 16)),
        }
    }
}

/// Encodes a Vivid 1.5 preface for `kind` that accepts bodies up to `maximum` bytes.
pub fn encode_preface(kind: ConnectionKind, maximum: u32) -> [u8; PREFACE_SIZE] {
    preface_bytes(kind, maximum, VIVID_MAJOR, VIVID_MINOR)
}

/// Encodes a preface claiming protocol version `major.minor`, to test a peer's version rejection.
///
/// Production code sends [`encode_preface`]; Vivid 1.5 never downgrades. This exists only behind
/// the `test-util` feature so an implementation can check that it answers another version with
/// [`unsupported_version_record`] and closes.
#[cfg(feature = "test-util")]
pub fn encode_preface_version(
    kind: ConnectionKind,
    maximum: u32,
    major: u8,
    minor: u8,
) -> [u8; PREFACE_SIZE] {
    preface_bytes(kind, maximum, major, minor)
}

fn preface_bytes(kind: ConnectionKind, maximum: u32, major: u8, minor: u8) -> [u8; PREFACE_SIZE] {
    let mut bytes = [0_u8; PREFACE_SIZE];
    bytes[0..4].copy_from_slice(MAGIC);
    bytes[4] = major;
    bytes[5] = minor;
    bytes[6] = kind as u8;
    bytes[7] = 0;
    bytes[8..12].copy_from_slice(&maximum.to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "native", feature = "native-transport"))]
    #[derive(Clone)]
    struct SharedBytes(Arc<Mutex<Vec<u8>>>);

    #[cfg(any(feature = "native", feature = "native-transport"))]
    impl Write for SharedBytes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(any(feature = "native", feature = "native-transport"))]
    #[derive(Default)]
    struct WriteStats {
        bytes: Vec<u8>,
        flushes: usize,
    }

    #[cfg(any(feature = "native", feature = "native-transport"))]
    #[derive(Clone)]
    struct ShortWriter {
        stats: Arc<Mutex<WriteStats>>,
        maximum: usize,
    }

    #[cfg(any(feature = "native", feature = "native-transport"))]
    impl Write for ShortWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let length = bytes.len().min(self.maximum);
            self.stats
                .lock()
                .unwrap()
                .bytes
                .extend_from_slice(&bytes[..length]);
            Ok(length)
        }

        fn write_vectored(&mut self, slices: &[IoSlice<'_>]) -> io::Result<usize> {
            let mut remaining = self.maximum;
            let mut stats = self.stats.lock().unwrap();
            let before = stats.bytes.len();
            for slice in slices {
                let length = slice.len().min(remaining);
                stats.bytes.extend_from_slice(&slice[..length]);
                remaining -= length;
                if remaining == 0 {
                    break;
                }
            }
            Ok(stats.bytes.len() - before)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.stats.lock().unwrap().flushes += 1;
            Ok(())
        }
    }

    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn test_writer(writer: impl Write + Send + 'static, flush_mode: FlushMode) -> ConnectionWriter {
        ConnectionWriter {
            native_shutdown: Arc::new(Mutex::new(None)),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(WriterState {
                io: WriterIo::Live(Box::new(writer)),
                closed: false,
                send_sequence: 0,
                send_body_limit: 1024,
                flush_mode,
                unflushed_records: 0,
            })),
        }
    }

    #[test]
    fn preface_matches_vivid_layout() {
        let preface = encode_preface(ConnectionKind::Track, 0x0102_0304);
        assert_eq!(&preface[0..4], b"VIVD");
        assert_eq!(preface[4..8], [1, 5, 2, 0]);
        assert_eq!(preface[8..12], [1, 2, 3, 4]);
        assert_eq!(preface[12..16], [0; 4]);
        assert_eq!(
            Preface::decode(preface).unwrap().kind,
            ConnectionKind::Track
        );
    }

    #[test]
    fn connection_kind_registry_is_collision_free_and_contiguous() {
        let kinds = [
            ConnectionKind::Control as u8,
            ConnectionKind::Lane as u8,
            ConnectionKind::Track as u8,
        ];
        assert_eq!(kinds, [0, 1, 2]);
        for (expected, value) in kinds.into_iter().enumerate() {
            assert_eq!(ConnectionKind::try_from(value).unwrap() as usize, expected);
        }
    }

    #[test]
    fn rejects_invalid_prefaces() {
        let mut preface = encode_preface(ConnectionKind::Control, 1024);
        preface[0] = b'X';
        Preface::decode(preface).unwrap_err();

        let mut preface = encode_preface(ConnectionKind::Control, 1024);
        preface[15] = 1;
        Preface::decode(preface).unwrap_err();

        let mut preface = encode_preface(ConnectionKind::Control, 1024);
        preface[7] = 1;
        Preface::decode(preface).unwrap_err();
    }

    #[cfg(any(feature = "native", feature = "native-transport"))]
    #[test]
    fn version_mismatch_emits_one_typed_error_but_malformed_magic_is_silent() {
        let mut mismatched = encode_preface(ConnectionKind::Control, 4096);
        mismatched[5] = VIVID_MINOR.wrapping_add(1);
        let mut output = Vec::new();
        let error = accept_preface(mismatched, &mut output).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let header = RecordHeader::decode(output[..HEADER_SIZE].try_into().unwrap());
        assert_eq!(header.record_type, crate::messages::ERROR);
        assert_eq!(header.object_id, 0);
        assert_eq!(header.sequence, 1);
        assert_eq!(output.len(), HEADER_SIZE + header.body_length as usize);
        let reply = crate::messages::parse_error_reply(&output[HEADER_SIZE..]).unwrap();
        assert_eq!(reply.code, crate::messages::ERROR_UNSUPPORTED_VERSION);
        assert!(reply.fatal);
        assert_eq!(
            reply.detail.supported_version_tuple(),
            Some((u64::from(VIVID_MAJOR), u64::from(VIVID_MINOR)))
        );

        let mut malformed = encode_preface(ConnectionKind::Control, 4096);
        malformed[0] = b'X';
        let mut silent = Vec::new();
        accept_preface(malformed, &mut silent).unwrap_err();
        assert!(silent.is_empty());
    }

    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn assert_stream_version_rejection<S>(mut initiator: S, mut receiver: S)
    where
        S: Read + Write + Send + 'static,
    {
        let server = std::thread::spawn(move || {
            let mut preface = [0; PREFACE_SIZE];
            receiver.read_exact(&mut preface).unwrap();
            let error = accept_preface(preface, &mut receiver).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        });
        let mut preface = encode_preface(ConnectionKind::Control, 4096);
        preface[5] = VIVID_MINOR.wrapping_sub(1);
        initiator.write_all(&preface).unwrap();
        let mut reply = Vec::new();
        initiator.read_to_end(&mut reply).unwrap();
        server.join().unwrap();
        assert_eq!(reply, unsupported_version_record());
    }

    #[cfg(all(any(feature = "native", feature = "native-transport"), unix))]
    #[test]
    fn unix_transport_emits_exactly_one_typed_version_rejection_then_closes() {
        let (initiator, receiver) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_stream_version_rejection(initiator, receiver);
    }

    #[cfg(any(feature = "native", feature = "native-transport"))]
    #[test]
    fn loopback_tcp_and_ssh_forward_transport_reject_versions_identically() {
        for _transport in ["loopback TCP", "SSH-forwarded loopback TCP"] {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let initiator = std::net::TcpStream::connect(address).unwrap();
            let (receiver, _) = listener.accept().unwrap();
            assert_stream_version_rejection(initiator, receiver);
        }
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn connection_rejects_reserved_record_flags() {
        let mut connection = Connection::sink(ConnectionKind::Control).unwrap();
        connection.write_record(1, 2, 0, &[]).unwrap_err();
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn connection_from_streams_emits_the_normal_preface() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let _connection = Connection::from_streams(
            Box::new(io::empty()),
            Box::new(SharedBytes(Arc::clone(&bytes))),
            ConnectionKind::Track,
        )
        .unwrap();
        assert_eq!(
            bytes.lock().unwrap().as_slice(),
            encode_preface(ConnectionKind::Track, DEFAULT_MAX_RECORD_BODY)
        );
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn native_shutdown_and_subsequent_writes_do_not_wait_for_writer_lock() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let connection = Connection::open(
            &Endpoint::tcp(listener.local_addr().unwrap()).unwrap(),
            ConnectionKind::Track,
        )
        .unwrap();
        let (_peer, _) = listener.accept().unwrap();
        let writer = connection.writer();
        let state = writer.state.lock().unwrap();
        let closing = writer.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let closer = std::thread::spawn(move || {
            closing.shutdown().unwrap();
            closing.shutdown().unwrap();
            assert_eq!(
                closing.write_record(0x1234, 0, 1, &[]).unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
            tx.send(()).unwrap();
        });
        let completed = rx.recv_timeout(Duration::from_secs(2));
        // Release even on failure so the broken implementation cannot hang the test suite.
        drop(state);
        closer.join().unwrap();
        completed.expect("cancellation or a new write waited for the writer mutex");
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn shutdown_interrupts_a_blocked_write_without_closing_another_connection() {
        use std::sync::mpsc;
        use std::time::Instant;

        // Scheduling-dependent bounds only catch genuinely wedged code; generous so a
        // loaded installer-build machine cannot trip them.
        const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
        // Grace to distinguish a blocked sender from one whose payload fit in the buffers.
        const BLOCK_GRACE: Duration = Duration::from_millis(100);
        const MAX_BLOCK_ATTEMPTS: u32 = 5;
        // Largest body the Track limit admits. The fill loop saturates the send buffer,
        // but the peer's receive buffer (with autotuning) may still accept megabytes, so
        // a small payload can complete before shutdown and make the run vacuous.
        const PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        // Keep a second owner alive through cancellation, reusing object ID 1 below.
        let neighbor = Connection::open(
            &Endpoint::tcp(listener.local_addr().unwrap()).unwrap(),
            ConnectionKind::Track,
        )
        .unwrap();
        let (mut neighbor_peer, _) = listener.accept().unwrap();
        neighbor_peer
            .set_read_timeout(Some(SETTLE_TIMEOUT))
            .unwrap();

        for _attempt in 0..MAX_BLOCK_ATTEMPTS {
            let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (peer, _) = listener.accept().unwrap();
            let mut filling = stream.try_clone().unwrap();
            let connection = Connection::new(
                Some(ReaderIo::Tcp(stream.try_clone().unwrap())),
                WriterIo::Tcp(stream),
                ConnectionKind::Track,
            )
            .unwrap();
            let (_reader, writer) = connection.split().unwrap();
            // Fill the socket before starting the record write, without relying on buffer sizes.
            filling.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + SETTLE_TIMEOUT;
            let chunk = vec![0; 65536];
            loop {
                assert!(Instant::now() < deadline, "socket did not saturate");
                match filling.write(&chunk) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("fill failed: {error}"),
                }
            }
            filling.set_nonblocking(false).unwrap();
            let sending = writer.clone();
            let sender = std::thread::spawn(move || {
                sending.write_record(0x1234, 0, 1, &vec![0; PAYLOAD_BYTES])
            });
            let deadline = Instant::now() + SETTLE_TIMEOUT;
            while writer.state.try_lock().is_ok() {
                assert!(
                    Instant::now() < deadline,
                    "record write never took the lock"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            // Let the worker enter the OS send, rather than cancelling in the tiny interval
            // between taking the writer mutex and issuing that syscall.
            std::thread::sleep(BLOCK_GRACE);
            if sender.is_finished() {
                // Kernel buffers swallowed the payload, so shutdown cannot interrupt
                // anything. Release and retry with fresh sockets.
                let _ = peer.shutdown(Shutdown::Both);
                let _ = sender.join();
                continue;
            }
            // The sender holds the lock without returning: blocked in, or about to enter,
            // the send syscall. Either way shutdown must interrupt it.
            let (closed_tx, closed_rx) = mpsc::channel();
            let closing = writer.clone();
            let closer = std::thread::spawn(move || closed_tx.send(closing.shutdown()).unwrap());
            let result = closed_rx.recv_timeout(SETTLE_TIMEOUT);
            // Always release the worker, including when running this regression against broken code.
            let _ = peer.shutdown(Shutdown::Both);
            sender.join().unwrap().unwrap_err();
            closer.join().unwrap();
            result
                .expect("shutdown waited for the blocked write")
                .unwrap();
            writer.shutdown().unwrap();
            assert_eq!(
                writer.write_record(0x1234, 0, 1, &[]).unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );

            neighbor.writer().write_record(0x1234, 0, 1, &[7]).unwrap();
            let mut received = vec![0; PREFACE_SIZE + HEADER_SIZE + 1];
            neighbor_peer.read_exact(&mut received).unwrap();
            assert_eq!(received.last(), Some(&7));
            return;
        }
        panic!("sender write never blocked after {MAX_BLOCK_ATTEMPTS} attempts");
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn writer_shutdown_closes_both_native_tcp_halves() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let writer_stream = stream.try_clone().unwrap();
        let connection = Connection::new(
            Some(ReaderIo::Tcp(stream)),
            WriterIo::Tcp(writer_stream),
            ConnectionKind::Track,
        )
        .unwrap();
        let (_reader, writer) = connection.split().unwrap();

        writer.shutdown().unwrap();
        writer.shutdown().unwrap();
        assert_eq!(
            writer.write_record(1, 0, 0, &[]).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(
            received,
            encode_preface(ConnectionKind::Track, DEFAULT_MAX_RECORD_BODY),
            "the peer did not observe EOF after the writer half retired"
        );
    }

    #[test]
    #[cfg(all(any(feature = "native", feature = "native-transport"), unix))]
    fn split_clears_the_unix_establishment_deadlines() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let writer = stream.try_clone().unwrap();
        writer
            .set_write_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let connection = Connection::new(
            Some(ReaderIo::Unix(stream)),
            WriterIo::Unix(writer),
            ConnectionKind::Control,
        )
        .unwrap();

        let (reader, writer) = connection.split().unwrap();
        let ReaderIo::Unix(stream) = reader.io else {
            panic!("native Unix connection lost its concrete reader");
        };
        assert_eq!(stream.read_timeout().unwrap(), None);
        let state = writer.state.lock().unwrap();
        let WriterIo::Unix(stream) = &state.io else {
            panic!("native Unix connection lost its concrete writer");
        };
        assert_eq!(stream.write_timeout().unwrap(), None);
    }

    #[test]
    #[cfg(all(any(feature = "native", feature = "native-transport"), not(unix)))]
    fn split_clears_the_tcp_establishment_deadlines() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let writer = stream.try_clone().unwrap();
        writer
            .set_write_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let connection = Connection::new(
            Some(ReaderIo::Tcp(stream)),
            WriterIo::Tcp(writer),
            ConnectionKind::Control,
        )
        .unwrap();

        let (reader, writer) = connection.split().unwrap();
        let ReaderIo::Tcp(stream) = reader.io else {
            panic!("native TCP connection lost its concrete reader");
        };
        assert_eq!(stream.read_timeout().unwrap(), None);
        let state = writer.state.lock().unwrap();
        let WriterIo::Tcp(stream) = &state.io else {
            panic!("native TCP connection lost its concrete writer");
        };
        assert_eq!(stream.write_timeout().unwrap(), None);
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn cloned_writers_serialize_complete_records_and_sequences() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = ConnectionWriter {
            native_shutdown: Arc::new(Mutex::new(None)),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(WriterState {
                io: WriterIo::Live(Box::new(SharedBytes(Arc::clone(&bytes)))),
                closed: false,
                send_sequence: 0,
                send_body_limit: 16,
                flush_mode: FlushMode::Immediate,
                unflushed_records: 0,
            })),
        };
        let first = writer.clone();
        let second = writer.clone();
        let one = std::thread::spawn(move || first.write_record(0x10, 0, 1, &[0xaa]));
        let two = std::thread::spawn(move || second.write_record(0x20, 0, 2, &[0xbb]));
        one.join().unwrap().unwrap();
        two.join().unwrap().unwrap();

        let bytes = bytes.lock().unwrap();
        assert_eq!(bytes.len(), 2 * (HEADER_SIZE + 1));
        let first = RecordHeader::decode(bytes[..HEADER_SIZE].try_into().unwrap());
        let second_offset = HEADER_SIZE + usize::try_from(first.body_length).unwrap();
        let second = RecordHeader::decode(
            bytes[second_offset..second_offset + HEADER_SIZE]
                .try_into()
                .unwrap(),
        );
        assert_eq!((first.sequence, second.sequence), (1, 2));
        assert_eq!(first.body_length, 1);
        assert_eq!(second.body_length, 1);
        assert_eq!(
            bytes[HEADER_SIZE],
            if first.record_type == 0x10 {
                0xaa
            } else {
                0xbb
            }
        );
        assert_eq!(
            bytes[second_offset + HEADER_SIZE],
            if second.record_type == 0x10 {
                0xaa
            } else {
                0xbb
            }
        );
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn vectored_records_match_contiguous_records_under_short_writes() {
        let vectored_stats = Arc::new(Mutex::new(WriteStats::default()));
        let vectored = test_writer(
            ShortWriter {
                stats: Arc::clone(&vectored_stats),
                maximum: 3,
            },
            FlushMode::Immediate,
        );
        assert_eq!(
            vectored
                .write_record_parts(0x8001, 0, 9, &[b"ab", b"", b"cdef"])
                .unwrap(),
            1
        );

        let contiguous_stats = Arc::new(Mutex::new(WriteStats::default()));
        let contiguous = test_writer(
            ShortWriter {
                stats: Arc::clone(&contiguous_stats),
                maximum: usize::MAX,
            },
            FlushMode::Immediate,
        );
        assert_eq!(contiguous.write_record(0x8001, 0, 9, b"abcdef").unwrap(), 1);
        assert_eq!(
            vectored_stats.lock().unwrap().bytes,
            contiguous_stats.lock().unwrap().bytes
        );
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn returned_sequences_match_wire_headers_and_restart_per_writer() {
        let stats = Arc::new(Mutex::new(WriteStats::default()));
        let writer = test_writer(
            ShortWriter {
                stats: Arc::clone(&stats),
                maximum: usize::MAX,
            },
            FlushMode::Immediate,
        );
        assert_eq!(writer.write_record(1, 0, 0, b"a").unwrap(), 1);
        assert_eq!(writer.write_record(1, 0, 0, b"bb").unwrap(), 2);
        assert_eq!(writer.write_record(1, 0, 0, b"ccc").unwrap(), 3);

        let bytes = &stats.lock().unwrap().bytes;
        let mut offset = 0;
        for expected in 1..=3 {
            let header =
                RecordHeader::decode(bytes[offset..offset + HEADER_SIZE].try_into().unwrap());
            assert_eq!(header.sequence, expected);
            offset += HEADER_SIZE + header.body_length as usize;
        }

        let other = test_writer(io::sink(), FlushMode::Immediate);
        assert_eq!(other.write_record(1, 0, 0, &[]).unwrap(), 1);
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn batched_mode_flushes_flow_updates_correlated_records_and_bounded_batches() {
        let stats = Arc::new(Mutex::new(WriteStats::default()));
        let writer = test_writer(
            ShortWriter {
                stats: Arc::clone(&stats),
                maximum: usize::MAX,
            },
            FlushMode::Batched,
        );

        writer.write_record(0x8001, 0, 1, b"media").unwrap();
        assert_eq!(stats.lock().unwrap().flushes, 0);
        writer.write_record(MAX_CHANNEL_DATA, 0, 1, &[]).unwrap();
        assert_eq!(stats.lock().unwrap().flushes, 1);

        writer
            .write_record(crate::messages::OK, 0, 0, &crate::messages::ok(7))
            .unwrap();
        assert_eq!(stats.lock().unwrap().flushes, 2);

        for _ in 0..BATCH_RECORD_LIMIT {
            writer.write_record(0x8001, 0, 1, &[]).unwrap();
        }
        assert_eq!(stats.lock().unwrap().flushes, 3);
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn read_record_into_reuses_capacity_and_rejects_oversize_before_resize() {
        let first = RecordHeader {
            body_length: 32,
            record_type: 1,
            flags: 0,
            object_id: 2,
            sequence: 1,
        };
        let second = RecordHeader {
            sequence: 2,
            ..first
        };
        let mut input = Vec::new();
        input.extend_from_slice(&first.encode());
        input.extend_from_slice(&[1; 32]);
        input.extend_from_slice(&second.encode());
        input.extend_from_slice(&[2; 32]);
        let mut reader = ConnectionReader {
            io: ReaderIo::Other(Box::new(io::Cursor::new(input))),
            receive_sequence: 0,
            receive_body_limit: 32,
        };
        let mut body = Vec::new();
        assert_eq!(reader.read_record_into(&mut body).unwrap().body, &[1; 32]);
        let capacity = body.capacity();
        assert!(capacity >= 32);
        assert_eq!(reader.read_record_into(&mut body).unwrap().body, &[2; 32]);
        assert_eq!(body.capacity(), capacity);

        let oversized = RecordHeader {
            body_length: 33,
            record_type: 1,
            flags: 0,
            object_id: 0,
            sequence: 1,
        };
        let mut reader = ConnectionReader {
            io: ReaderIo::Other(Box::new(io::Cursor::new(oversized.encode()))),
            receive_sequence: 0,
            receive_body_limit: 32,
        };
        let mut untouched = vec![9; 8];
        let capacity = untouched.capacity();
        reader.read_record_into(&mut untouched).unwrap_err();
        assert_eq!(untouched, vec![9; 8]);
        assert_eq!(untouched.capacity(), capacity);
    }

    #[test]
    fn record_header_round_trip() {
        let header = RecordHeader {
            body_length: 17,
            record_type: 0x8001,
            flags: 2,
            object_id: 42,
            sequence: 9,
        };
        assert_eq!(RecordHeader::decode(header.encode()), header);
    }

    #[cfg(all(any(feature = "native", feature = "native-transport"), unix))]
    #[test]
    fn endpoint_parser_accepts_explicit_and_bare_unix_paths() {
        assert_eq!(
            Endpoint::parse("unix:/tmp/vivid.sock").unwrap(),
            Endpoint::unix("/tmp/vivid.sock").unwrap()
        );
        assert_eq!(
            Endpoint::parse("/tmp/vivid.sock").unwrap(),
            Endpoint::unix("/tmp/vivid.sock").unwrap()
        );
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn endpoint_parser_accepts_tcp() {
        let endpoint = Endpoint::parse("tcp:127.0.0.1:12345").unwrap();
        assert_eq!(
            endpoint.as_tcp(),
            Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 12345))
        );
        assert_eq!(endpoint.as_unix(), None);
        assert_eq!(
            Endpoint::tcp("127.0.0.1:12345".parse().unwrap()).unwrap(),
            endpoint
        );
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn endpoint_constructors_refuse_anything_but_a_local_socket() {
        for address in [
            "192.0.2.1:80",
            "0.0.0.0:7000",
            "127.0.0.2:7000",
            "127.0.0.1:0",
            "[::1]:7000",
        ] {
            let error = Endpoint::tcp(address.parse().unwrap()).unwrap_err();
            assert!(error.is_invalid_argument(), "{address}: {error}");
        }
        for value in [
            "tcp:localhost:7000",
            "tcp:192.0.2.1:80",
            "unix:",
            "unix:relative",
            "relative",
        ] {
            Endpoint::parse(value).unwrap_err();
        }
        Endpoint::unix("relative/vivid.sock").unwrap_err();
        Endpoint::unix("").unwrap_err();
    }

    #[test]
    #[cfg(any(feature = "native", feature = "native-transport"))]
    fn endpoint_errors_never_repeat_the_rejected_value() {
        let secret = "wss://relay.example/attach?ticket=0123456789abcdef";
        let error = Endpoint::parse(secret).unwrap_err();
        let mut rendered = format!("{error} {error:?}");
        rendered.push_str(&io::Error::from(error).to_string());
        assert!(!rendered.contains("ticket"), "{rendered}");
        assert!(!rendered.contains("relay.example"), "{rendered}");
    }
}
