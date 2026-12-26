//! What the PostgreSQL server reports on the wire but tokio-postgres keeps to itself.
//!
//! tokio-postgres drops the transaction status of `ReadyForQuery` (`I` idle, `T` in a
//! transaction block, `E` failed transaction block) and, in the simple query protocol, what
//! `RowDescription` says about each column (type OID, and the table OID and column number it
//! comes from). [`Sniffer`] sits under the protocol codec (on the plain socket,
//! or on the decrypted side of TLS), reads the backend messages as they pass and records both
//! in a shared [`Watch`]. It never changes a byte.
//!
//! The transaction status is the server's own view, so the UI is right however the state
//! changed: the app's BEGIN, a `BEGIN` / `COMMIT` typed by the user, an error that aborted the
//! block, a function that committed.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::TxStatus;

/// `SSLRequest`: length 8, code 80877103.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

/// Largest `RowDescription` read (a few thousand columns); a bigger one is queued empty.
const MAX_ROW_DESCRIPTION: usize = 1 << 20;

/// State shared between the sniffer (I/O task) and the connection.
#[derive(Default)]
pub struct Watch {
    /// Status byte of the last `ReadyForQuery`; 0 before the first one.
    status: AtomicU8,
    /// Backend process id from `BackendKeyData` (0 before it arrives): the session's
    /// `pid` in `pg_stat_activity`, so the server status page can mark the app's own.
    backend_pid: AtomicU32,
    /// `ParameterStatus` said `standard_conforming_strings = off` last.
    backslash_escapes: AtomicBool,
    /// Columns of each `RowDescription`, oldest first.
    row_types: Mutex<VecDeque<Vec<WireColumn>>>,
}

/// What `RowDescription` says about one column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireColumn {
    pub type_oid: u32,
    /// Table the column was read from (0: an expression or not a plain column).
    pub table_oid: u32,
    /// Its column number (`attnum`); 0 when there is no table.
    pub attnum: i16,
}

impl Watch {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn tx_status(&self) -> TxStatus {
        match self.status.load(Ordering::SeqCst) {
            b'T' => TxStatus::Active,
            b'E' => TxStatus::Failed,
            _ => TxStatus::Idle,
        }
    }

    /// The server process serving this connection (`pg_backend_pid()`), once known.
    pub fn backend_pid(&self) -> Option<u32> {
        Some(self.backend_pid.load(Ordering::SeqCst)).filter(|&p| p != 0)
    }

    /// `standard_conforming_strings` is on: a backslash in `'…'` is a character. The server says
    /// so at the start and after each change.
    pub fn standard_strings(&self) -> bool {
        !self.backslash_escapes.load(Ordering::SeqCst)
    }

    /// Forgets queued row descriptions (before a new simple query).
    pub fn clear_row_types(&self) {
        self.row_types
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Columns of the oldest `RowDescription` not taken yet (empty when it was too big to read).
    pub fn take_row_types(&self) -> Option<Vec<WireColumn>> {
        self.row_types
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    fn ready(&self, status: u8) {
        self.status.store(status, Ordering::SeqCst);
    }

    fn row_description(&self, oids: Vec<WireColumn>) {
        let mut q = self.row_types.lock().unwrap_or_else(|e| e.into_inner());
        // Descriptions of queries nobody reads types for (metadata, prepare) must not pile up.
        if q.len() >= 64 {
            q.pop_front();
        }
        q.push_back(oids);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Nothing written yet: the first message tells whether TLS is requested.
    Start,
    /// `SSLRequest` sent: the server answers with one unframed byte.
    SslReply,
    /// Framed backend messages.
    Framed,
    /// TLS took over this layer (the decrypted side has its own sniffer).
    Off,
}

/// Incremental parser of backend messages (type byte, 4-byte length, payload).
struct Parser {
    mode: Mode,
    first: Vec<u8>,
    header: [u8; 5],
    header_len: usize,
    /// Payload bytes of the current message still to come.
    remaining: usize,
    /// Collected payload (only for `Z`, `T`, `K` and `S`).
    payload: Vec<u8>,
    collect: bool,
}

impl Parser {
    fn new() -> Self {
        Self {
            mode: Mode::Start,
            first: Vec::with_capacity(8),
            header: [0; 5],
            header_len: 0,
            remaining: 0,
            payload: Vec::new(),
            collect: false,
        }
    }

    fn wrote(&mut self, bytes: &[u8]) {
        if self.mode != Mode::Start {
            return;
        }
        let take = (8 - self.first.len()).min(bytes.len());
        self.first.extend_from_slice(&bytes[..take]);
        if self.first.len() == 8 {
            self.mode = if self.first == SSL_REQUEST {
                Mode::SslReply
            } else {
                Mode::Framed
            };
            self.first = Vec::new();
        }
    }

    fn read(&mut self, mut bytes: &[u8], watch: &Watch) {
        while !bytes.is_empty() {
            match self.mode {
                Mode::Off => return,
                Mode::SslReply => match bytes[0] {
                    b'S' => {
                        self.mode = Mode::Off;
                        return;
                    }
                    b'N' => {
                        self.mode = Mode::Framed;
                        bytes = &bytes[1..];
                    }
                    // An ErrorResponse (very old server): framed from here on.
                    _ => self.mode = Mode::Framed,
                },
                Mode::Start | Mode::Framed => {
                    self.mode = Mode::Framed;
                    bytes = self.framed(bytes, watch);
                }
            }
        }
    }

    /// Consumes part of a message; returns the rest of `bytes`.
    fn framed<'a>(&mut self, bytes: &'a [u8], watch: &Watch) -> &'a [u8] {
        if self.header_len < 5 {
            let take = (5 - self.header_len).min(bytes.len());
            self.header[self.header_len..self.header_len + take].copy_from_slice(&bytes[..take]);
            self.header_len += take;
            if self.header_len < 5 {
                return &[];
            }
            let len = u32::from_be_bytes([
                self.header[1],
                self.header[2],
                self.header[3],
                self.header[4],
            ]) as usize;
            self.remaining = len.saturating_sub(4);
            let kind = self.header[0];
            self.collect = (kind == b'Z' || kind == b'T' || kind == b'K' || kind == b'S')
                && self.remaining <= MAX_ROW_DESCRIPTION;
            if kind == b'T' && !self.collect {
                // Still one entry per description, so the queue stays in step with the results.
                watch.row_description(Vec::new());
            }
            self.payload.clear();
            let rest = &bytes[take..];
            if self.remaining == 0 {
                self.finish(watch);
            }
            return rest;
        }
        let take = self.remaining.min(bytes.len());
        if self.collect {
            self.payload.extend_from_slice(&bytes[..take]);
        }
        self.remaining -= take;
        if self.remaining == 0 {
            self.finish(watch);
        }
        &bytes[take..]
    }

    fn finish(&mut self, watch: &Watch) {
        if self.collect {
            match self.header[0] {
                b'Z' => {
                    if let Some(&s) = self.payload.first() {
                        watch.ready(s);
                    }
                }
                b'T' => watch
                    .row_description(row_description_columns(&self.payload).unwrap_or_default()),
                // ParameterStatus: name\0value\0.
                b'S' => {
                    if let Some(v) = self.payload.strip_prefix(b"standard_conforming_strings\0") {
                        watch.backslash_escapes.store(v == b"off\0", Ordering::SeqCst);
                    }
                }
                // BackendKeyData: process id (4), secret key.
                b'K' => {
                    if let Some(b) = self.payload.get(..4) {
                        watch.backend_pid.store(
                            u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
                            Ordering::SeqCst,
                        );
                    }
                }
                _ => {}
            }
        }
        self.header_len = 0;
        self.collect = false;
        self.payload.clear();
    }
}

/// The columns of a `RowDescription` payload.
fn row_description_columns(p: &[u8]) -> Option<Vec<WireColumn>> {
    let n = u16::from_be_bytes([*p.first()?, *p.get(1)?]) as usize;
    let mut at = 2;
    let mut out = Vec::with_capacity(n);
    let u32_at = |at: usize| {
        p.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    for _ in 0..n {
        // name\0, table oid (4), attnum (2), type oid (4), typlen (2), typmod (4), format (2)
        let nul = p.get(at..)?.iter().position(|&b| b == 0)?;
        at += nul + 1;
        let table_oid = u32_at(at)?;
        let attnum = p
            .get(at + 4..at + 6)
            .map(|b| i16::from_be_bytes([b[0], b[1]]))?;
        let type_oid = u32_at(at + 6)?;
        out.push(WireColumn {
            type_oid,
            table_oid,
            attnum,
        });
        at += 4 + 2 + 4 + 2 + 4 + 2;
    }
    Some(out)
}

/// Passes bytes through unchanged, watching the backend messages.
pub struct Sniffer<S> {
    inner: S,
    watch: Arc<Watch>,
    parser: Parser,
}

impl<S> Sniffer<S> {
    pub fn new(inner: S, watch: Arc<Watch>) -> Self {
        Self {
            inner,
            watch,
            parser: Parser::new(),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Sniffer<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let r = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &r {
            let new = &buf.filled()[before..];
            this.parser.read(new, &this.watch);
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Sniffer<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            this.parser.wrote(&buf[..*n]);
        }
        r
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// TCP or (for a host that is a directory, like libpq) a Unix socket.
pub enum PgSocket {
    Tcp(tokio::net::TcpStream),
    Unix(crate::platform::ipc::Stream),
}

impl AsyncRead for PgSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            PgSocket::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            PgSocket::Unix(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for PgSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            PgSocket::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            PgSocket::Unix(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            PgSocket::Tcp(s) => Pin::new(s).poll_flush(cx),
            PgSocket::Unix(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            PgSocket::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            PgSocket::Unix(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Opens the socket like libpq: a host starting with `/` is the directory of a Unix socket,
/// anything else goes to [`crate::net::connect`]. TCP keepalive on, no Nagle.
pub async fn open_socket(host: &str, port: u16) -> io::Result<PgSocket> {
    if host.starts_with('/') {
        let path = std::path::Path::new(host).join(format!(".s.PGSQL.{port}"));
        return Ok(PgSocket::Unix(crate::platform::ipc::connect_unix(&path).await?));
    }
    Ok(PgSocket::Tcp(crate::net::connect(host, port).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![kind];
        v.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn row_description(oids: &[u32]) -> Vec<u8> {
        let mut p = (oids.len() as u16).to_be_bytes().to_vec();
        for (i, oid) in oids.iter().enumerate() {
            p.extend_from_slice(format!("col{i}").as_bytes());
            p.push(0);
            p.extend_from_slice(&(16384 + i as u32).to_be_bytes());
            p.extend_from_slice(&(i as i16 + 1).to_be_bytes());
            p.extend_from_slice(&oid.to_be_bytes());
            p.extend_from_slice(&4i16.to_be_bytes());
            p.extend_from_slice(&(-1i32).to_be_bytes());
            p.extend_from_slice(&0u16.to_be_bytes());
        }
        msg(b'T', &p)
    }

    fn startup() -> Vec<u8> {
        let mut v = 9u32.to_be_bytes().to_vec();
        v.extend_from_slice(&[0, 3, 0, 0, 0]);
        v
    }

    #[test]
    fn tracks_ready_for_query_across_split_reads() {
        let watch = Watch::new();
        let mut p = Parser::new();
        p.wrote(&startup());
        let mut stream = Vec::new();
        stream.extend(msg(b'R', &[0, 0, 0, 0]));
        stream.extend(msg(b'S', b"server_version\x0017\x00"));
        stream.extend(msg(b'S', b"standard_conforming_strings\0off\0"));
        stream.extend(msg(b'Z', b"I"));
        stream.extend(msg(b'C', b"BEGIN\x00"));
        stream.extend(msg(b'Z', b"T"));
        // Byte by byte: the parser must not depend on read boundaries.
        let mut statuses = Vec::new();
        for b in &stream {
            p.read(std::slice::from_ref(b), &watch);
            statuses.push(watch.tx_status());
        }
        assert_eq!(watch.tx_status(), TxStatus::Active);
        assert!(statuses.contains(&TxStatus::Idle));
        assert!(!watch.standard_strings());
        p.read(&msg(b'S', b"standard_conforming_strings\0on\0"), &watch);
        assert!(watch.standard_strings());
        p.read(&msg(b'E', b"SERROR\x00\x00"), &watch);
        p.read(&msg(b'Z', b"E"), &watch);
        assert_eq!(watch.tx_status(), TxStatus::Failed);
        p.read(
            &[msg(b'C', b"ROLLBACK\x00"), msg(b'Z', b"I")].concat(),
            &watch,
        );
        assert_eq!(watch.tx_status(), TxStatus::Idle);
    }

    #[test]
    fn backend_key_data_gives_the_pid() {
        let watch = Watch::new();
        let mut p = Parser::new();
        p.wrote(&startup());
        assert_eq!(watch.backend_pid(), None);
        let mut key = 4242u32.to_be_bytes().to_vec();
        key.extend_from_slice(&[9, 9, 9, 9]);
        let stream = [msg(b'K', &key), msg(b'Z', b"I")].concat();
        // Split inside the message.
        p.read(&stream[..6], &watch);
        p.read(&stream[6..], &watch);
        assert_eq!(watch.backend_pid(), Some(4242));
    }

    #[test]
    fn ssl_reply_byte_is_not_a_message() {
        // Server refuses TLS ('N'), the connection continues in plain text.
        let watch = Watch::new();
        let mut p = Parser::new();
        p.wrote(&SSL_REQUEST);
        let mut bytes = vec![b'N'];
        bytes.extend(msg(b'Z', b"T"));
        p.read(&bytes, &watch);
        assert_eq!(watch.tx_status(), TxStatus::Active);

        // Server accepts ('S'): the rest is TLS records, never parsed on this layer.
        let watch = Watch::new();
        let mut p = Parser::new();
        p.wrote(&SSL_REQUEST[..3]);
        p.wrote(&SSL_REQUEST[3..]);
        p.read(&[b'S', 0x16, 0x03, 0x03, b'Z', 0, 0, 0, 5, b'E'], &watch);
        assert_eq!(watch.tx_status(), TxStatus::Idle);
    }

    #[test]
    fn row_descriptions_queue_type_oids() {
        let watch = Watch::new();
        let mut p = Parser::new();
        p.wrote(&startup());
        let mut bytes = row_description(&[23, 17, 25]);
        bytes.extend(msg(b'D', &[0, 0]));
        bytes.extend(row_description(&[1700]));
        for chunk in bytes.chunks(3) {
            p.read(chunk, &watch);
        }
        let types = |cols: Option<Vec<WireColumn>>| {
            cols.map(|c| c.iter().map(|w| w.type_oid).collect::<Vec<_>>())
        };
        let first = watch.take_row_types();
        assert_eq!(types(first.clone()), Some(vec![23, 17, 25]));
        let first = first.unwrap();
        assert_eq!((first[1].table_oid, first[1].attnum), (16385, 2));
        assert_eq!(types(watch.take_row_types()), Some(vec![1700]));
        assert_eq!(watch.take_row_types(), None);
        p.read(&row_description(&[16]), &watch);
        watch.clear_row_types();
        assert_eq!(watch.take_row_types(), None);
    }
}
