//! Binary wire protocol (spec §3). All integers are little-endian.

use anyhow::{Context, Result, bail, ensure};
use std::io::{Read, Write};

pub const PROTO_VER: u16 = 2;
pub const DEFAULT_PORT: u16 = 47800;

pub const DATA_BIND_MAGIC: [u8; 4] = *b"TSFB";
pub const BLOCK_MAGIC: [u8; 4] = *b"TSFD";

pub const CTRL_HDR_LEN: usize = 8;
pub const BLOCK_HDR_LEN: usize = 32;
pub const DATA_BIND_LEN: usize = 21;
pub const REC_HDR_LEN: usize = 17;

pub const MAX_CTRL_PAYLOAD: usize = 64 << 20;
/// Largest control payload accepted while the handshake is not authenticated yet (no zstd either).
pub const MAX_PRE_AUTH_PAYLOAD: usize = 64 << 10;
pub const MANIFEST_BATCH_MAX: usize = 2000;
pub const MAX_ACKS_PER_MSG: usize = 8192;

/// A Tailpipe server puts [`server_id`] in the message of every successful `HELLO_ACK`.
pub const SERVER_ID_PREFIX: &str = "tailpipe/";

pub fn server_id() -> String {
    format!("{SERVER_ID_PREFIX}{}", env!("CARGO_PKG_VERSION"))
}

/// `FILE_RESULT` with this FileID reports a fatal session error (extension).
pub const SESSION_FID: u32 = u32::MAX;

/// Control message types (`MsgType`).
pub mod msg {
    pub const HELLO: u8 = 0x01;
    pub const AUTH_CHALLENGE: u8 = 0x02;
    pub const AUTH_RESPONSE: u8 = 0x03;
    pub const HELLO_ACK: u8 = 0x04;
    pub const MANIFEST_BATCH: u8 = 0x05;
    pub const DIFF_RESPONSE: u8 = 0x06;
    pub const BLOCK_ACK: u8 = 0x07;
    pub const BLOCK_NACK: u8 = 0x08;
    pub const SESSION_FINISH: u8 = 0x09;
    pub const HEARTBEAT: u8 = 0x0A;
    /// Extension: per-file result reported by the receiver.
    pub const FILE_RESULT: u8 = 0x0B;
    /// Receiver -> sender (PUSH with `client_flag::ASK_CONFLICTS`): files that would overwrite.
    pub const CONFLICTS: u8 = 0x0C;
    /// Sender -> receiver: the conflicting files to overwrite; the rest are skipped.
    pub const RESOLVE: u8 = 0x0D;
    /// Receiver -> sender (PULL): the client is waiting for a user decision before sending DIFF.
    pub const CONFLICT_PENDING: u8 = 0x0E;
    /// Server -> client during `op::BENCH`: `ElapsedMs(4B)` `Bytes(8B)`, every 250 ms.
    pub const BENCH_REPORT: u8 = 0x0F;
    /// Server -> client after a LIST with `client_flag::DIR_SIZES` (0.4.1): `FileID(4B)`
    /// `Bytes(8B)` `Files(8B)` `Flags(1B)` (bit 0 done, bit 1 partial), the size of a listed
    /// folder so far.
    pub const DIR_SIZE: u8 = 0x10;
}

/// `msg::DIR_SIZE` flags byte; any other bit set makes the message malformed.
pub mod dir_size_flag {
    /// The folder is finished.
    pub const DONE: u8 = 0x1;
    /// Some folder below could not be read, so the totals are a lower bound.
    pub const PARTIAL: u8 = 0x2;
}

/// Control frame header flags.
pub mod ctrl_flag {
    /// Payload is zstd-compressed (used for MANIFEST_BATCH).
    pub const ZSTD: u8 = 0x01;
}

/// SOLID_BLOCK_FRAME flags.
pub mod bflag {
    pub const COMPRESSED: u8 = 0x01;
    pub const RETRANSMIT: u8 = 0x02;
    pub const END_OF_STREAM: u8 = 0x04;
}

pub mod comp_algo {
    pub const NONE: u8 = 0x00;
    pub const ZSTD: u8 = 0x01;
}

/// Solid-block record types.
pub mod rec {
    pub const FILE_OPEN: u8 = 0x01;
    pub const FILE_CHUNK: u8 = 0x02;
    pub const FILE_COMMIT: u8 = 0x03;
    pub const DIR_CREATE: u8 = 0x04;
    /// Extension: the sender could not read the source; discard the partial file.
    pub const FILE_ABORT: u8 = 0x05;
}

pub mod action {
    pub const SKIP: u8 = 0;
    pub const FULL: u8 = 1;
    pub const RESUME: u8 = 2;
    /// An existing, different file; the client decides (only with `client_flag::ASK_CONFLICTS`).
    pub const CONFLICT: u8 = 3;
}

/// `HELLO.client_flags` bits.
pub mod client_flag {
    /// Mark would-be overwrites as `action::CONFLICT` and ask before applying the diff.
    pub const ASK_CONFLICTS: u32 = 0x1;
    /// The sender may move its zstd level between 1 and its own cap, starting at
    /// `HELLO.zstd_level` (0.4.0). Older servers ignore the bit and keep the level fixed.
    pub const ADAPTIVE_ZSTD: u32 = 0x2;
    /// With `op::LIST`: after the final MANIFEST_BATCH, go on with the size of each listed
    /// folder in `DIR_SIZE` messages (0.4.1). Older servers ignore the bit and close after
    /// the listing.
    pub const DIR_SIZES: u32 = 0x4;
}

pub mod attr {
    pub const DIR: u16 = 0x0001;
    pub const READONLY: u16 = 0x0002;
}

/// Transfer direction requested by the client (HELLO extension).
pub mod op {
    /// Client sends files to the server.
    pub const PUSH: u8 = 1;
    /// Client receives files from the server.
    pub const PULL: u8 = 2;
    /// Extension: one-level folder listing (MANIFEST_BATCH of direct children, then close;
    /// with `client_flag::DIR_SIZES` the listed folders' DIR_SIZE messages come before the close).
    pub const LIST: u8 = 3;
    /// Extension (0.4.0): bandwidth measurement. `HELLO.path` is `"upload"` or `"download"`
    /// (seen from the client); data connections carry throwaway bytes, see `crate::bench`.
    pub const BENCH: u8 = 4;
}

/// HELLO_ACK status codes.
pub mod status {
    pub const OK: u8 = 0;
    pub const AUTH_FAILED: u8 = 1;
    pub const VERSION_MISMATCH: u8 = 2;
    pub const BAD_PATH: u8 = 3;
    pub const DENIED: u8 = 4;
    pub const BUSY: u8 = 5;
    pub const INTERNAL: u8 = 6;

    pub fn name(s: u8) -> &'static str {
        match s {
            OK => "OK",
            AUTH_FAILED => "authentication failed",
            VERSION_MISMATCH => "protocol version mismatch",
            BAD_PATH => "bad path",
            DENIED => "operation not allowed",
            BUSY => "server busy",
            INTERNAL => "internal server error",
            _ => "unknown status",
        }
    }
}

/// FILE_RESULT status codes.
pub mod file_status {
    pub const OK: u8 = 0;
    pub const HASH_MISMATCH: u8 = 1;
    pub const IO_ERROR: u8 = 2;
    pub const INVALID_NAME: u8 = 3;
    pub const ABORTED: u8 = 4;
    pub const INCOMPLETE: u8 = 5;
    pub const UNSAFE_PATH: u8 = 6;

    pub fn name(s: u8) -> &'static str {
        match s {
            OK => "ok",
            HASH_MISMATCH => "hash mismatch",
            IO_ERROR => "I/O error",
            INVALID_NAME => "invalid name",
            ABORTED => "aborted by sender",
            INCOMPLETE => "incomplete",
            UNSAFE_PATH => "unsafe path",
            _ => "unknown",
        }
    }
}

pub mod nack_reason {
    pub const CHECKSUM: u8 = 1;
    pub const DECODE: u8 = 2;
}

// ---------------------------------------------------------------------------
// Little-endian byte helpers

#[derive(Default)]
pub struct Buf(pub Vec<u8>);

impl Buf {
    pub fn with_capacity(n: usize) -> Self {
        Buf(Vec::with_capacity(n))
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    /// String with a 2-byte length prefix (truncated to 65535 bytes on a char boundary).
    pub fn str16(&mut self, s: &str) -> &mut Self {
        let mut end = s.len().min(u16::MAX as usize);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.u16(end as u16);
        self.bytes(&s.as_bytes()[..end])
    }
}

pub struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Cur { b, p: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.b.len() - self.p
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(self.remaining() >= n, "truncated message (need {n}, have {})", self.remaining());
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    pub fn arr<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.arr()?))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    pub fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.arr()?))
    }
    pub fn str16(&mut self) -> Result<String> {
        let n = self.u16()? as usize;
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).context("string is not valid UTF-8")
    }
    pub fn finish(&self) -> Result<()> {
        ensure!(self.remaining() == 0, "{} trailing bytes in message", self.remaining());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Control messages

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub proto_ver: u16,
    pub slab_size: u32,
    pub streams: u8,
    pub zstd_level: u8,
    pub client_flags: u32,
    /// Extension: [`op::PUSH`], [`op::PULL`] or [`op::LIST`].
    pub op: u8,
    /// Extension: storage namespace on the server. `""` = default root.
    pub namespace: String,
    /// Extension: path inside the namespace (POSIX separators).
    /// PUSH: destination directory. PULL: source file or directory.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAck {
    pub status: u8,
    pub session_id: [u8; 16],
    pub slab_size: u32,
    pub streams: u8,
    /// Extension: human-readable detail (mostly for errors).
    pub message: String,
    /// Extension: the server's proof that it knows the PSK ([`crate::auth::server_proof`] over
    /// both nonces and [`HelloAck::signed_bytes`]). Sent with every successful HELLO_ACK.
    pub proof: Option<[u8; 32]>,
}

impl HelloAck {
    /// The fields the server proof covers: everything but the proof itself, as on the wire.
    pub fn signed_bytes(&self) -> Vec<u8> {
        let mut b = Buf::with_capacity(32 + self.message.len());
        b.u8(self.status).bytes(&self.session_id).u32(self.slab_size).u8(self.streams).str16(&self.message);
        b.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub file_id: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub attr: u16,
    pub rel_path: String,
}

impl FileEntry {
    pub fn is_dir(&self) -> bool {
        self.attr & attr::DIR != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileAction {
    pub file_id: u32,
    pub action: u8,
    pub resume_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTotals {
    pub files: u64,
    pub raw_bytes: u64,
    pub wire_bytes: u64,
}

/// One entry of `CONFLICTS`: the existing file on the receiving side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictInfo {
    pub file_id: u32,
    pub size: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    Hello(Hello),
    AuthChallenge([u8; 32]),
    /// The client's own nonce and `HMAC(PSK, client domain || server nonce || client nonce)`.
    AuthResponse {
        nonce: [u8; 32],
        mac: [u8; 32],
    },
    HelloAck(HelloAck),
    Manifest {
        seq: u32,
        is_final: bool,
        entries: Vec<FileEntry>,
    },
    Diff {
        seq: u32,
        actions: Vec<FileAction>,
    },
    BlockAck(Vec<u64>),
    BlockNack {
        seq: u64,
        reason: u8,
    },
    Finish(SessionTotals),
    Heartbeat(u64),
    FileResult {
        file_id: u32,
        status: u8,
        message: String,
    },
    Conflicts(Vec<ConflictInfo>),
    Resolve(Vec<u32>),
    ConflictPending,
    /// `op::BENCH`, server -> client: time since the session was accepted and the bytes
    /// received (upload) or written (download) so far on all data connections.
    BenchReport {
        elapsed_ms: u32,
        bytes: u64,
    },
    /// After a LIST with `client_flag::DIR_SIZES`, server -> client: everything below the
    /// listed folder `file_id` (its MANIFEST FileID) so far; `done` once that folder is
    /// finished; `partial` when some folder below could not be read (a lower bound).
    DirSize {
        file_id: u32,
        bytes: u64,
        files: u64,
        done: bool,
        partial: bool,
    },
}

impl Msg {
    pub fn type_name(&self) -> &'static str {
        match self {
            Msg::Hello(_) => "HELLO",
            Msg::AuthChallenge(_) => "AUTH_CHALLENGE",
            Msg::AuthResponse { .. } => "AUTH_RESPONSE",
            Msg::HelloAck(_) => "HELLO_ACK",
            Msg::Manifest { .. } => "MANIFEST_BATCH",
            Msg::Diff { .. } => "DIFF_RESPONSE",
            Msg::BlockAck(_) => "BLOCK_ACK",
            Msg::BlockNack { .. } => "BLOCK_NACK",
            Msg::Finish(_) => "SESSION_FINISH",
            Msg::Heartbeat(_) => "HEARTBEAT",
            Msg::FileResult { .. } => "FILE_RESULT",
            Msg::Conflicts(_) => "CONFLICTS",
            Msg::Resolve(_) => "RESOLVE",
            Msg::ConflictPending => "CONFLICT_PENDING",
            Msg::BenchReport { .. } => "BENCH_REPORT",
            Msg::DirSize { .. } => "DIR_SIZE",
        }
    }

    /// Serialize to `(MsgType, Flags, Payload)`.
    pub fn encode(&self) -> Result<(u8, u8, Vec<u8>)> {
        let mut b = Buf::with_capacity(64);
        let mut flags = 0u8;
        let t = match self {
            Msg::Hello(h) => {
                b.u16(h.proto_ver)
                    .u32(h.slab_size)
                    .u8(h.streams)
                    .u8(h.zstd_level)
                    .u32(h.client_flags)
                    .u8(h.op)
                    .str16(&h.namespace)
                    .str16(&h.path);
                msg::HELLO
            }
            Msg::AuthChallenge(n) => {
                b.bytes(n);
                msg::AUTH_CHALLENGE
            }
            Msg::AuthResponse { nonce, mac } => {
                b.bytes(nonce).bytes(mac);
                msg::AUTH_RESPONSE
            }
            Msg::HelloAck(a) => {
                b.bytes(&a.signed_bytes());
                if let Some(p) = &a.proof {
                    b.bytes(p);
                }
                msg::HELLO_ACK
            }
            Msg::Manifest { seq, is_final, entries } => {
                b.u32(*seq).u8(*is_final as u8).u32(entries.len() as u32);
                for e in entries {
                    b.u32(e.file_id).u64(e.size).i64(e.mtime_ns).u16(e.attr).str16(&e.rel_path);
                }
                if b.0.len() > 1024 {
                    let z = zstd::bulk::compress(&b.0, 3).context("compress manifest")?;
                    if z.len() < b.0.len() {
                        b.0 = z;
                        flags |= ctrl_flag::ZSTD;
                    }
                }
                msg::MANIFEST_BATCH
            }
            Msg::Diff { seq, actions } => {
                b.u32(*seq).u32(actions.len() as u32);
                for a in actions {
                    b.u32(a.file_id).u8(a.action).u64(a.resume_offset);
                }
                msg::DIFF_RESPONSE
            }
            Msg::BlockAck(seqs) => {
                ensure!(seqs.len() <= u16::MAX as usize, "too many acks in one message");
                b.u16(seqs.len() as u16);
                for s in seqs {
                    b.u64(*s);
                }
                msg::BLOCK_ACK
            }
            Msg::BlockNack { seq, reason } => {
                b.u64(*seq).u8(*reason);
                msg::BLOCK_NACK
            }
            Msg::Finish(t) => {
                b.u64(t.files).u64(t.raw_bytes).u64(t.wire_bytes);
                msg::SESSION_FINISH
            }
            Msg::Heartbeat(ts) => {
                b.u64(*ts);
                msg::HEARTBEAT
            }
            Msg::FileResult { file_id, status, message } => {
                b.u32(*file_id).u8(*status).str16(message);
                msg::FILE_RESULT
            }
            Msg::Conflicts(list) => {
                b.u32(list.len() as u32);
                for c in list {
                    b.u32(c.file_id).u64(c.size).i64(c.mtime_ns);
                }
                msg::CONFLICTS
            }
            Msg::Resolve(ids) => {
                b.u32(ids.len() as u32);
                for id in ids {
                    b.u32(*id);
                }
                msg::RESOLVE
            }
            Msg::ConflictPending => msg::CONFLICT_PENDING,
            Msg::BenchReport { elapsed_ms, bytes } => {
                b.u32(*elapsed_ms).u64(*bytes);
                msg::BENCH_REPORT
            }
            Msg::DirSize { file_id, bytes, files, done, partial } => {
                let flags =
                    if *done { dir_size_flag::DONE } else { 0 } | if *partial { dir_size_flag::PARTIAL } else { 0 };
                b.u32(*file_id).u64(*bytes).u64(*files).u8(flags);
                msg::DIR_SIZE
            }
        };
        ensure!(b.0.len() <= MAX_CTRL_PAYLOAD, "control payload too large");
        Ok((t, flags, b.0))
    }

    pub fn decode(t: u8, flags: u8, payload: &[u8]) -> Result<Msg> {
        let decompressed;
        let payload = if flags & ctrl_flag::ZSTD != 0 {
            decompressed = zstd::bulk::decompress(payload, MAX_CTRL_PAYLOAD).context("decompress control payload")?;
            &decompressed[..]
        } else {
            payload
        };
        let mut c = Cur::new(payload);
        let m = match t {
            msg::HELLO => {
                let mut h = Hello {
                    proto_ver: c.u16()?,
                    slab_size: c.u32()?,
                    streams: c.u8()?,
                    zstd_level: c.u8()?,
                    client_flags: c.u32()?,
                    op: op::PUSH,
                    namespace: String::new(),
                    path: String::new(),
                };
                if c.remaining() > 0 {
                    h.op = c.u8()?;
                    h.namespace = c.str16()?;
                    h.path = c.str16()?;
                }
                Msg::Hello(h)
            }
            msg::AUTH_CHALLENGE => Msg::AuthChallenge(c.arr()?),
            msg::AUTH_RESPONSE => Msg::AuthResponse { nonce: c.arr()?, mac: c.arr()? },
            msg::HELLO_ACK => {
                let mut a = HelloAck {
                    status: c.u8()?,
                    session_id: c.arr()?,
                    slab_size: c.u32()?,
                    streams: c.u8()?,
                    message: String::new(),
                    proof: None,
                };
                if c.remaining() > 0 {
                    a.message = c.str16()?;
                }
                if c.remaining() == 32 {
                    a.proof = Some(c.arr()?);
                }
                Msg::HelloAck(a)
            }
            msg::MANIFEST_BATCH => {
                let seq = c.u32()?;
                let is_final = c.u8()? != 0;
                let n = c.u32()? as usize;
                ensure!(n <= MANIFEST_BATCH_MAX * 4, "manifest batch too large ({n})");
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    entries.push(FileEntry {
                        file_id: c.u32()?,
                        size: c.u64()?,
                        mtime_ns: c.i64()?,
                        attr: c.u16()?,
                        rel_path: c.str16()?,
                    });
                }
                Msg::Manifest { seq, is_final, entries }
            }
            msg::DIFF_RESPONSE => {
                let seq = c.u32()?;
                let n = c.u32()? as usize;
                ensure!(n <= c.remaining() / 13, "diff count exceeds payload");
                let mut actions = Vec::with_capacity(n);
                for _ in 0..n {
                    actions.push(FileAction { file_id: c.u32()?, action: c.u8()?, resume_offset: c.u64()? });
                }
                Msg::Diff { seq, actions }
            }
            msg::BLOCK_ACK => {
                let n = c.u16()? as usize;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(c.u64()?);
                }
                Msg::BlockAck(v)
            }
            msg::BLOCK_NACK => Msg::BlockNack { seq: c.u64()?, reason: c.u8()? },
            msg::SESSION_FINISH => {
                Msg::Finish(SessionTotals { files: c.u64()?, raw_bytes: c.u64()?, wire_bytes: c.u64()? })
            }
            msg::HEARTBEAT => Msg::Heartbeat(c.u64()?),
            msg::FILE_RESULT => Msg::FileResult { file_id: c.u32()?, status: c.u8()?, message: c.str16()? },
            msg::CONFLICTS => {
                let n = c.u32()? as usize;
                ensure!(n <= c.remaining() / 20, "conflict count exceeds payload");
                let mut v = Vec::with_capacity(n);
                let mut ids = std::collections::HashSet::with_capacity(n);
                for _ in 0..n {
                    let info = ConflictInfo { file_id: c.u32()?, size: c.u64()?, mtime_ns: c.i64()? };
                    ensure!(ids.insert(info.file_id), "CONFLICTS names FileID {} twice", info.file_id);
                    v.push(info);
                }
                Msg::Conflicts(v)
            }
            msg::RESOLVE => {
                let n = c.u32()? as usize;
                ensure!(n <= c.remaining() / 4, "resolve count exceeds payload");
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(c.u32()?);
                }
                Msg::Resolve(v)
            }
            msg::CONFLICT_PENDING => Msg::ConflictPending,
            msg::BENCH_REPORT => Msg::BenchReport { elapsed_ms: c.u32()?, bytes: c.u64()? },
            msg::DIR_SIZE => {
                let (file_id, bytes, files) = (c.u32()?, c.u64()?, c.u64()?);
                let flags = c.u8()?;
                let known = dir_size_flag::DONE | dir_size_flag::PARTIAL;
                ensure!(flags & !known == 0, "DIR_SIZE flags 0x{flags:02x} has unknown bits");
                let done = flags & dir_size_flag::DONE != 0;
                let partial = flags & dir_size_flag::PARTIAL != 0;
                Msg::DirSize { file_id, bytes, files, done, partial }
            }
            other => bail!("unknown control message type 0x{other:02x}"),
        };
        c.finish()?;
        Ok(m)
    }
}

/// Write one control frame (header + payload) with a single `write_all`.
pub fn write_msg<W: Write>(w: &mut W, m: &Msg) -> Result<()> {
    let (t, flags, payload) = m.encode()?;
    let mut frame = Vec::with_capacity(CTRL_HDR_LEN + payload.len());
    frame.push(t);
    frame.push(flags);
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    w.write_all(&frame)?;
    Ok(())
}

/// Read one control frame. I/O errors are returned as `std::io::Error` inside anyhow.
pub fn read_msg<R: Read>(r: &mut R) -> Result<Msg> {
    read_frame(r, MAX_CTRL_PAYLOAD, true)
}

/// Read one handshake frame from a peer that has not authenticated yet: at most
/// [`MAX_PRE_AUTH_PAYLOAD`] bytes and never compressed.
pub fn read_msg_pre_auth<R: Read>(r: &mut R) -> Result<Msg> {
    read_frame(r, MAX_PRE_AUTH_PAYLOAD, false)
}

fn read_frame<R: Read>(r: &mut R, limit: usize, allow_zstd: bool) -> Result<Msg> {
    let mut h = [0u8; CTRL_HDR_LEN];
    r.read_exact(&mut h)?;
    let len = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
    ensure!(len <= limit, "control payload length {len} exceeds limit");
    ensure!(allow_zstd || h[1] & ctrl_flag::ZSTD == 0, "compressed control message before authentication");
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Msg::decode(h[0], h[1], &payload).with_context(|| format!("decode control message type 0x{:02x}", h[0]))
}

// ---------------------------------------------------------------------------
// Data channel

pub fn encode_data_bind(session_id: &[u8; 16], stream_index: u8) -> [u8; DATA_BIND_LEN] {
    let mut b = [0u8; DATA_BIND_LEN];
    b[..4].copy_from_slice(&DATA_BIND_MAGIC);
    b[4..20].copy_from_slice(session_id);
    b[20] = stream_index;
    b
}

pub fn decode_data_bind(b: &[u8; DATA_BIND_LEN]) -> Result<([u8; 16], u8)> {
    ensure!(b[..4] == DATA_BIND_MAGIC, "bad DATA_BIND magic");
    Ok((b[4..20].try_into().unwrap(), b[20]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockHeader {
    pub seq: u64,
    pub flags: u8,
    pub comp: u8,
    pub raw_len: u32,
    pub payload_len: u32,
    pub hash: u64,
}

impl BlockHeader {
    pub fn encode(&self) -> [u8; BLOCK_HDR_LEN] {
        let mut b = [0u8; BLOCK_HDR_LEN];
        b[0..4].copy_from_slice(&BLOCK_MAGIC);
        b[4..12].copy_from_slice(&self.seq.to_le_bytes());
        b[12] = self.flags;
        b[13] = self.comp;
        // 14..16 reserved
        b[16..20].copy_from_slice(&self.raw_len.to_le_bytes());
        b[20..24].copy_from_slice(&self.payload_len.to_le_bytes());
        b[24..32].copy_from_slice(&self.hash.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8; BLOCK_HDR_LEN]) -> Result<Self> {
        ensure!(b[0..4] == BLOCK_MAGIC, "bad block magic (stream out of sync)");
        Ok(BlockHeader {
            seq: u64::from_le_bytes(b[4..12].try_into().unwrap()),
            flags: b[12],
            comp: b[13],
            raw_len: u32::from_le_bytes(b[16..20].try_into().unwrap()),
            payload_len: u32::from_le_bytes(b[20..24].try_into().unwrap()),
            hash: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        })
    }

    pub fn eos() -> Self {
        BlockHeader { flags: bflag::END_OF_STREAM, ..Default::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_id_has_prefix() {
        assert!(server_id().starts_with(SERVER_ID_PREFIX));
        assert!(server_id().len() > SERVER_ID_PREFIX.len());
    }

    fn roundtrip(m: Msg) {
        let mut v = Vec::new();
        write_msg(&mut v, &m).unwrap();
        let back = read_msg(&mut &v[..]).unwrap();
        assert_eq!(m, back);
    }

    #[test]
    fn control_roundtrips() {
        roundtrip(Msg::Hello(Hello {
            proto_ver: PROTO_VER,
            slab_size: 4 << 20,
            streams: 4,
            zstd_level: 1,
            client_flags: 0,
            op: op::PULL,
            namespace: String::new(),
            path: "photos/2026".into(),
        }));
        roundtrip(Msg::AuthChallenge([7; 32]));
        roundtrip(Msg::AuthResponse { nonce: [8; 32], mac: [9; 32] });
        roundtrip(Msg::HelloAck(HelloAck {
            status: status::OK,
            session_id: [3; 16],
            slab_size: 4 << 20,
            streams: 4,
            message: "hi".into(),
            proof: None,
        }));
        roundtrip(Msg::HelloAck(HelloAck {
            status: status::OK,
            session_id: [3; 16],
            slab_size: 4 << 20,
            streams: 4,
            message: String::new(),
            proof: Some([5; 32]),
        }));
        let entries: Vec<FileEntry> = (0..3000)
            .map(|i| FileEntry {
                file_id: i,
                size: i as u64 * 1000,
                mtime_ns: -5 + i as i64,
                attr: (i % 2) as u16,
                rel_path: format!("dir/sub/파일_{i}.txt"),
            })
            .collect();
        roundtrip(Msg::Manifest { seq: 2, is_final: true, entries });
        roundtrip(Msg::Diff {
            seq: 2,
            actions: vec![FileAction { file_id: 1, action: action::RESUME, resume_offset: 1 << 26 }],
        });
        roundtrip(Msg::BlockAck(vec![1, 2, u64::MAX]));
        roundtrip(Msg::BlockNack { seq: 5, reason: nack_reason::CHECKSUM });
        roundtrip(Msg::Finish(SessionTotals { files: 1, raw_bytes: 2, wire_bytes: 3 }));
        roundtrip(Msg::Heartbeat(123));
        roundtrip(Msg::FileResult { file_id: 4, status: file_status::HASH_MISMATCH, message: "x".into() });
    }

    #[test]
    fn manifest_is_compressed_on_wire() {
        let entries: Vec<FileEntry> = (0..2000)
            .map(|i| FileEntry { file_id: i, size: 4096, mtime_ns: 0, attr: 0, rel_path: format!("src/module_{i}.rs") })
            .collect();
        let (_, flags, payload) = Msg::Manifest { seq: 0, is_final: false, entries }.encode().unwrap();
        assert_eq!(flags & ctrl_flag::ZSTD, ctrl_flag::ZSTD);
        assert!(payload.len() < 2000 * 20);
    }

    #[test]
    fn block_header_is_32_bytes_and_roundtrips() {
        let h = BlockHeader {
            seq: 77,
            flags: bflag::COMPRESSED,
            comp: comp_algo::ZSTD,
            raw_len: 4 << 20,
            payload_len: 1234,
            hash: 0xdead_beef,
        };
        let e = h.encode();
        assert_eq!(e.len(), 32);
        assert_eq!(&e[0..4], b"TSFD");
        assert_eq!(BlockHeader::decode(&e).unwrap(), h);
        let mut bad = e;
        bad[0] = b'X';
        assert!(BlockHeader::decode(&bad).is_err());
    }

    #[test]
    fn conflicts_and_resolve_roundtrip() {
        roundtrip(Msg::Conflicts(vec![
            ConflictInfo { file_id: 0, size: 5, mtime_ns: -1 },
            ConflictInfo { file_id: 7, size: u64::MAX, mtime_ns: 1_700_000_000_000_000_000 },
        ]));
        roundtrip(Msg::Conflicts(Vec::new()));
        roundtrip(Msg::Resolve(vec![3, 9, u32::MAX - 1]));
        roundtrip(Msg::Resolve(Vec::new()));
        roundtrip(Msg::ConflictPending);
        let (t, f, payload) = Msg::Conflicts(vec![ConflictInfo { file_id: 1, size: 2, mtime_ns: 3 }]).encode().unwrap();
        assert_eq!(t, msg::CONFLICTS);
        assert_eq!(payload.len(), 4 + 20);
        assert!(Msg::decode(t, f, &payload[..payload.len() - 1]).is_err());
        let mut huge = payload.clone();
        huge[..4].copy_from_slice(&1000u32.to_le_bytes());
        assert!(Msg::decode(t, f, &huge).is_err());
        assert_eq!(Msg::Resolve(vec![1]).encode().unwrap().0, msg::RESOLVE);
    }

    #[test]
    fn bench_report_roundtrip() {
        roundtrip(Msg::BenchReport { elapsed_ms: 250, bytes: 7 << 20 });
        roundtrip(Msg::BenchReport { elapsed_ms: u32::MAX, bytes: u64::MAX });
        let (t, f, payload) = Msg::BenchReport { elapsed_ms: 1, bytes: 2 }.encode().unwrap();
        assert_eq!((t, f, payload.len()), (msg::BENCH_REPORT, 0, 12));
        assert!(Msg::decode(t, f, &payload[..11]).is_err());
    }

    #[test]
    fn dir_size_roundtrip() {
        let size = |file_id, bytes, files, done, partial| Msg::DirSize { file_id, bytes, files, done, partial };
        roundtrip(size(0, 0, 0, false, false));
        roundtrip(size(7, 5 << 40, 123_456, true, false));
        roundtrip(size(8, 5, 6, false, true));
        roundtrip(size(u32::MAX, u64::MAX, u64::MAX, true, true));
        let flags = |done, partial| size(1, 2, 3, done, partial).encode().unwrap().2[20];
        assert_eq!([flags(false, false), flags(true, false), flags(false, true), flags(true, true)], [0, 1, 2, 3]);
        let (t, f, payload) = size(1, 2, 3, true, false).encode().unwrap();
        assert_eq!((t, f, payload.len()), (msg::DIR_SIZE, 0, 21));
        assert!(Msg::decode(t, f, &payload[..20]).is_err(), "short payload");
        for bit in 2..8 {
            let mut bad = payload.clone();
            bad[20] |= 1 << bit;
            let e = Msg::decode(t, f, &bad).unwrap_err();
            assert!(format!("{e:#}").contains("flags"), "{e:#}");
        }
        let mut long = payload;
        long.push(0);
        assert!(Msg::decode(t, f, &long).is_err(), "trailing byte");
    }

    #[test]
    fn conflicts_with_a_repeated_file_id_are_rejected() {
        let twice = vec![ConflictInfo { file_id: 4, size: 1, mtime_ns: 0 }; 2];
        let (t, f, payload) = Msg::Conflicts(twice).encode().unwrap();
        let e = Msg::decode(t, f, &payload).unwrap_err();
        assert!(format!("{e:#}").contains("twice"), "{e:#}");
    }

    fn frame(t: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![t, flags, 0, 0];
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn pre_auth_reads_are_small_and_uncompressed() {
        // A normal handshake message passes.
        let mut v = Vec::new();
        write_msg(&mut v, &Msg::AuthResponse { nonce: [1; 32], mac: [2; 32] }).unwrap();
        assert!(read_msg_pre_auth(&mut &v[..]).is_ok());
        // A length above 64 KiB is refused from the header alone (no payload needed).
        let mut big = frame(msg::HELLO, 0, &[]);
        big[4..8].copy_from_slice(&((MAX_PRE_AUTH_PAYLOAD + 1) as u32).to_le_bytes());
        let e = read_msg_pre_auth(&mut &big[..]).unwrap_err();
        assert!(format!("{e:#}").contains("exceeds limit"), "{e:#}");
        // Exactly the limit is fine as far as the size check goes (it fails to decode later).
        let at = frame(msg::HELLO, 0, &vec![0u8; MAX_PRE_AUTH_PAYLOAD]);
        let e = read_msg_pre_auth(&mut &at[..]).unwrap_err();
        assert!(!format!("{e:#}").contains("exceeds limit"), "{e:#}");
        // The same oversized frame is fine after authentication.
        assert!(read_msg(&mut &at[..]).is_err_and(|e| !format!("{e:#}").contains("exceeds limit")));
        // zstd is refused before authentication, before decompressing anything.
        let z = zstd::bulk::compress(&[0u8; 4096], 3).unwrap();
        let zf = frame(msg::HELLO, ctrl_flag::ZSTD, &z);
        let e = read_msg_pre_auth(&mut &zf[..]).unwrap_err();
        assert!(format!("{e:#}").contains("compressed"), "{e:#}");
    }

    #[test]
    fn hello_ack_proof_is_optional_and_not_signed() {
        let a = HelloAck {
            status: status::OK,
            session_id: [1; 16],
            slab_size: 1 << 20,
            streams: 2,
            message: "m".into(),
            proof: Some([7; 32]),
        };
        let unsigned = HelloAck { proof: None, ..a.clone() };
        assert_eq!(a.signed_bytes(), unsigned.signed_bytes());
        let (_, _, payload) = Msg::HelloAck(a).encode().unwrap();
        assert_eq!(payload.len(), unsigned.signed_bytes().len() + 32);
    }

    #[test]
    fn data_bind_roundtrip() {
        let b = encode_data_bind(&[5; 16], 3);
        assert_eq!(b.len(), 21);
        assert_eq!(decode_data_bind(&b).unwrap(), ([5; 16], 3));
    }
}
