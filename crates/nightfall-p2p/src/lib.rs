//! Nightfall P2P: newline-delimited JSON messages over TCP.

mod socks;
pub use socks::{looks_like_dial_target, SocksProxy};

use nightfall_consensus::Block;
use nightfall_ledger::Transaction;
use nightfall_types::{Hash256, NetworkId, MAX_MESSAGE_BYTES, WIRE_VERSION};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// Never request more than this many blocks in one round trip.
pub const MAX_BLOCKS_PER_REQUEST: usize = 128;

/// Cap on addresses accepted from a single peer exchange.
pub const MAX_PEERS_PER_MSG: usize = 32;

/// Combine an observed source IP with the port a peer advertised.
///
/// Returns `None` for anything that is not a usable dial target.
pub fn dialable_addr(observed: &str, advertised_port: u16) -> Option<String> {
    if advertised_port == 0 {
        return None;
    }
    let sock: std::net::SocketAddr = observed.parse().ok()?;
    let ip = sock.ip();
    if ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    Some(match ip {
        std::net::IpAddr::V4(v4) => format!("{v4}:{advertised_port}"),
        std::net::IpAddr::V6(v6) => format!("[{v6}]:{advertised_port}"),
    })
}

/// An address we are willing to hand to a stranger as a place to dial.
///
/// Hostnames (compiled-in seeds) pass. Literal IPs must be globally routable
/// and not a documented reserved block. `.onion` stays off this list — a
/// browser or a clearnet wallet cannot use it, and publishing one leaks that
/// the node is reachable only through Tor.
pub fn is_directory_addr(addr: &str) -> bool {
    let addr = addr.trim();
    if addr.is_empty() || !looks_like_dial_target(addr) {
        return false;
    }
    if addr.contains(".onion") {
        return false;
    }
    // Hostname: seed.example:17891 — not an IP, so the directory may name it.
    if let Ok(sock) = addr.parse::<std::net::SocketAddr>() {
        return ip_is_globally_reachable(sock.ip()) && sock.port() != 0;
    }
    if let Some(rest) = addr.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once("]:") {
            if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
                return ip_is_globally_reachable(std::net::IpAddr::V6(ip));
            }
        }
        return false;
    }
    let Some((host, _)) = addr.rsplit_once(':') else {
        return false;
    };
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return host
            .parse::<std::net::Ipv4Addr>()
            .map(|ip| ip_is_globally_reachable(std::net::IpAddr::V4(ip)))
            .unwrap_or(false);
    }
    // DNS name. Refuse empty labels and raw IPs that failed above.
    !host.is_empty()
        && host.contains('.')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn ip_is_globally_reachable(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            !v4.is_unspecified()
                && !v4.is_loopback()
                && !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && !v4.is_documentation()
                && (v4.octets()[0] != 100 || v4.octets()[1] & 0xc0 != 0x40) // 100.64/10
        }
        std::net::IpAddr::V6(v6) => {
            // Mapped IPv4 must follow the IPv4 filter.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_is_globally_reachable(std::net::IpAddr::V4(v4));
            }
            let b = v6.octets();
            let documentation = b[0] == 0x20 && b[1] == 0x01 && b[2] == 0x0d && b[3] == 0xb8;
            !v6.is_unspecified()
                && !v6.is_loopback()
                && !v6.is_multicast()
                && !is_unique_local_v6(v6)
                // fe80::/10: link-local. fec0::/10: site-local.
                && !(b[0] == 0xfe && (b[1] & 0xc0) == 0x80)
                && !(b[0] == 0xfe && (b[1] & 0xc0) == 0xc0)
                // 2001:db8::/32: documentation-only.
                && !documentation
        }
    }
}

fn is_unique_local_v6(ip: std::net::Ipv6Addr) -> bool {
    // fc00::/7
    ip.octets()[0] & 0xfe == 0xfc
}

pub fn network_magic(network: NetworkId) -> [u8; 4] {
    match network {
        NetworkId::Mainnet => *b"NFL2",
        NetworkId::Testnet => *b"NFT2",
        NetworkId::Devnet => *b"NFD2",
    }
}

pub fn default_listen_addr(network: NetworkId) -> String {
    format!("0.0.0.0:{}", network.default_p2p_port())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerMsg {
    Hello {
        wire: u32,
        network: NetworkId,
        genesis: String,
        height: u64,
        tip: String,
        agent: String,
        /// Port this node accepts connections on.
        ///
        /// Only the port: the address a peer should dial is this port combined
        /// with the source IP they observed us connecting from. Advertising a
        /// full address would mean advertising `0.0.0.0`, and recording the
        /// inbound *ephemeral* source port instead would give an address that
        /// stops working the moment the connection closes — which is why block
        /// propagation used to be one-directional.
        #[serde(default)]
        listen_port: u16,
        /// Lowest block body this node still holds, and whether it pruned.
        ///
        /// A pruned node validates every new block and proves the supply
        /// invariant exactly like an archive — but it cannot answer
        /// `GetBlocks` below `first_height`. Without saying so in the
        /// handshake the only way to find that out is to ask and receive an
        /// empty answer, which the sync loop cannot distinguish from "the
        /// chain ends here" and treats as a reason to stop. A network of
        /// pruned nodes would then be unable to bootstrap anyone new.
        ///
        /// `serde(default)` on purpose: a node built before these fields
        /// simply omits them and is read as an archive at height 0, which is
        /// what it is. No wire version bump, nothing to coordinate.
        #[serde(default)]
        pruned: bool,
        #[serde(default)]
        first_height: u64,
        /// Can read byte arrays as `"hex:…"` strings (2.0). See
        /// [`write_msg_mode`]. An older node omits it and gets plain JSON.
        #[serde(default)]
        compact: bool,
    },
    HelloOk {
        wire: u32,
        network: NetworkId,
        genesis: String,
        height: u64,
        tip: String,
        #[serde(default)]
        listen_port: u16,
        /// Lowest block body this node still holds, and whether it pruned.
        ///
        /// A pruned node validates every new block and proves the supply
        /// invariant exactly like an archive — but it cannot answer
        /// `GetBlocks` below `first_height`. Without saying so in the
        /// handshake the only way to find that out is to ask and receive an
        /// empty answer, which the sync loop cannot distinguish from "the
        /// chain ends here" and treats as a reason to stop. A network of
        /// pruned nodes would then be unable to bootstrap anyone new.
        ///
        /// `serde(default)` on purpose: a node built before these fields
        /// simply omits them and is read as an archive at height 0, which is
        /// what it is. No wire version bump, nothing to coordinate.
        #[serde(default)]
        pruned: bool,
        #[serde(default)]
        first_height: u64,
        /// See `Hello::compact`.
        #[serde(default)]
        compact: bool,
    },
    /// Ask a peer for the addresses it knows.
    GetPeers,
    Peers {
        addrs: Vec<String>,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    GetBlocks {
        from_height: u64,
        limit: usize,
    },
    Blocks {
        blocks: Vec<Block>,
    },
    InvBlock {
        hash: String,
        height: u64,
    },
    GetBlock {
        hash: String,
    },
    Block {
        block: Block,
    },
    Tx {
        tx: Transaction,
    },
    GetStatus,
    Status {
        height: u64,
        tip: String,
        bits: u32,
        peers: usize,
        mempool: usize,
    },
    Error {
        message: String,
    },
}

/// JSON payload budget. `read_msg` counts the trailing newline against
/// `MAX_MESSAGE_BYTES`, so the serialized JSON itself gets one byte less.
const MAX_WIRE_PAYLOAD_BYTES: usize = MAX_MESSAGE_BYTES - 1;

/// Serialization sink that refuses to grow past the wire limit.
///
/// This matters on the sending side too: serializing an oversized peer message
/// into an ordinary `String` first defeats the receive-side allocation bound.
struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(4096.min(limit)),
            limit,
        }
    }
}

impl std::io::Write for BoundedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.bytes.len().checked_add(buf.len()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "peer message size overflow",
            )
        })?;

        if next > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("peer message exceeds {MAX_MESSAGE_BYTES} bytes"),
            ));
        }

        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encode_wire_line<T: Serialize + ?Sized>(value: &T) -> std::io::Result<Vec<u8>> {
    let mut out = BoundedBuffer::new(MAX_WIRE_PAYLOAD_BYTES);
    serde_json::to_writer(&mut out, value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    out.bytes.push(b'\n');
    Ok(out.bytes)
}

// ------------------------------------------------------------ compact wire --
//
// serde_json writes every byte array as decimal numbers — about 3.4
// characters per byte. A range proof alone is 672 bytes. Between two 2.0
// nodes byte arrays travel as `"hex:<hex>"` strings instead, about 2
// characters per byte, so the same block is a third smaller on the wire.
//
// Negotiated, not assumed: each side says `compact: true` in its hello, and
// only then writes the compact form. Reading always accepts both, so a
// message is never refused for its spelling.

/// Arrays shorter than this stay as they are; nothing that small is worth it.
const COMPACT_MIN_LEN: usize = 16;
const COMPACT_PREFIX: &[u8] = b"hex:";

/// Plain JSON a compact message may be built from. Plain spends about 3.4
/// characters per byte where compact spends 2, so anything that compacts to
/// one legal frame is well inside twice the frame.
const MAX_PLAIN_FOR_COMPACT: usize = 2 * MAX_MESSAGE_BYTES;

/// What one compact line may expand to: a hex pair (2 characters) becomes at
/// most `255,` (4 characters), so twice the frame plus a little slack.
const MAX_EXPANDED_BYTES: usize = 2 * MAX_MESSAGE_BYTES + 64;

fn wire_err(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_owned())
}

/// Index just past the JSON string token that opens at `start`.
fn json_string_end(text: &[u8], start: usize) -> std::io::Result<usize> {
    let mut i = start + 1;
    while i < text.len() {
        match text[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    Err(wire_err("unterminated string in peer message"))
}

/// When `text[start]` opens an array of at least [`COMPACT_MIN_LEN`] plain
/// integers 0..=255, the bytes and the index just past the `]`.
fn byte_array_at(text: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    let mut i = start + 1;
    let mut out = Vec::new();
    loop {
        let first = i;
        let mut value: u16 = 0;
        while let Some(d) = text.get(i).filter(|c| c.is_ascii_digit()) {
            value = value * 10 + u16::from(d - b'0');
            i += 1;
            if value > 255 || i - first > 3 {
                return None;
            }
        }
        if i == first || (i - first > 1 && text[first] == b'0') {
            return None;
        }
        out.push(value as u8);
        match text.get(i) {
            Some(b',') => i += 1,
            Some(b']') => break,
            _ => return None,
        }
    }
    (out.len() >= COMPACT_MIN_LEN).then_some((out, i + 1))
}

/// Rewrite serde_json output in the compact spelling, as text.
///
/// 2.0.0 built a generic JSON tree for this — one `serde_json::Value` per
/// byte, about 32 bytes of memory for every byte sent (audit U02). This walks
/// the text once instead. A real string that happens to start with `hex:` is
/// written with its first letter escaped (`hex:`): it reads back as the
/// same string, and the reader never mistakes it for bytes.
fn compact_json(plain: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(plain.len());
    let mut i = 0;
    while i < plain.len() {
        match plain[i] {
            b'"' => {
                let end = json_string_end(plain, i)?;
                if plain[i + 1..end].starts_with(COMPACT_PREFIX) {
                    out.extend_from_slice(b"\"\\u0068");
                    out.extend_from_slice(&plain[i + 2..end]);
                } else {
                    out.extend_from_slice(&plain[i..end]);
                }
                i = end;
            }
            b'[' => match byte_array_at(plain, i) {
                Some((bytes, end)) => {
                    out.push(b'"');
                    out.extend_from_slice(COMPACT_PREFIX);
                    out.extend_from_slice(hex::encode(bytes).as_bytes());
                    out.push(b'"');
                    i = end;
                }
                None => {
                    out.push(b'[');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(out)
}

fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Turn every raw `"hex:…"` string back into a JSON number array, as text,
/// so the typed parser sees exactly what a plain peer would have sent.
/// Bounded: the result never exceeds [`MAX_EXPANDED_BYTES`].
fn expand_json(text: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len().saturating_mul(3) / 2);
    let mut i = 0;
    while i < text.len() {
        if text[i] != b'"' {
            out.push(text[i]);
            i += 1;
            continue;
        }
        let end = json_string_end(text, i)?;
        let inner = &text[i + 1..end - 1];
        match inner.strip_prefix(COMPACT_PREFIX) {
            Some(digits) => {
                if digits.len() % 2 != 0 {
                    return Err(wire_err("bad compact byte array"));
                }
                out.push(b'[');
                let (pairs, _) = digits.as_chunks::<2>();
                for (n, [a, b]) in pairs.iter().enumerate() {
                    let (Some(hi), Some(lo)) = (hex_nibble(*a), hex_nibble(*b)) else {
                        return Err(wire_err("bad compact byte array"));
                    };
                    if n > 0 {
                        out.push(b',');
                    }
                    let b = hi * 16 + lo;
                    if b >= 100 {
                        out.push(b'0' + b / 100);
                    }
                    if b >= 10 {
                        out.push(b'0' + (b / 10) % 10);
                    }
                    out.push(b'0' + b % 10);
                }
                out.push(b']');
            }
            None => out.extend_from_slice(&text[i..end]),
        }
        if out.len() > MAX_EXPANDED_BYTES {
            return Err(wire_err("compact peer message expands beyond its budget"));
        }
        i = end;
    }
    Ok(out)
}

/// Memory all compact decodes may hold at once. A reader that would exceed it
/// waits for the others instead of adding to the peak; one decode on its own
/// is always allowed, so nothing can be starved for good.
const DECODE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

struct DecodeBudget {
    in_flight: std::sync::Mutex<usize>,
    freed: std::sync::Condvar,
}

fn decode_budget() -> &'static DecodeBudget {
    static BUDGET: std::sync::OnceLock<DecodeBudget> = std::sync::OnceLock::new();
    BUDGET.get_or_init(|| DecodeBudget {
        in_flight: std::sync::Mutex::new(0),
        freed: std::sync::Condvar::new(),
    })
}

struct DecodePermit(usize);

impl DecodePermit {
    fn acquire(bytes: usize) -> Self {
        let budget = decode_budget();
        let mut held = budget.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        while *held > 0 && *held + bytes > DECODE_BUDGET_BYTES {
            held = budget.freed.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        *held += bytes;
        Self(bytes)
    }
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        let budget = decode_budget();
        let mut held = budget.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        *held = held.saturating_sub(self.0);
        budget.freed.notify_all();
    }
}

fn encode_wire_line_compact<T: Serialize + ?Sized>(value: &T) -> std::io::Result<Vec<u8>> {
    let mut plain = BoundedBuffer::new(MAX_PLAIN_FOR_COMPACT);
    serde_json::to_writer(&mut plain, value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let mut line = compact_json(&plain.bytes)?;
    if line.len() > MAX_WIRE_PAYLOAD_BYTES {
        return Err(wire_err(&format!(
            "peer message exceeds {MAX_MESSAGE_BYTES} bytes"
        )));
    }
    line.push(b'\n');
    Ok(line)
}

fn fits_wire<T: Serialize + ?Sized>(value: &T) -> bool {
    let mut out = BoundedBuffer::new(MAX_WIRE_PAYLOAD_BYTES);
    serde_json::to_writer(&mut out, value).is_ok()
}

/// Whether `value` fits one frame in the spelling this session writes.
fn fits_wire_mode<T: Serialize + ?Sized>(value: &T, compact: bool) -> bool {
    if compact {
        encode_wire_line_compact(value).is_ok()
    } else {
        fits_wire(value)
    }
}

/// Borrowed representation of the `Blocks` wire message, avoiding clones while
/// measuring candidate prefixes.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BorrowedPeerMsg<'a> {
    Blocks { blocks: &'a [Block] },
}

fn largest_fitting_prefix<F>(len: usize, mut fits: F) -> usize
where
    F: FnMut(usize) -> bool,
{
    let mut low = 0usize;
    let mut high = len;

    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if fits(mid) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }

    low
}

/// Trim a `Blocks` response to the largest prefix that can be represented as
/// one legal P2P frame.
///
/// Returning an empty batch for a non-empty input would falsely mean "chain
/// ends here", so a single unrepresentable block is an explicit error instead.
pub fn fit_blocks_response(blocks: Vec<Block>) -> std::io::Result<Vec<Block>> {
    fit_blocks_response_mode(blocks, false)
}

/// [`fit_blocks_response`], measured in the spelling the session writes —
/// a block that only fits compact is sent to a compact peer (audit U03).
pub fn fit_blocks_response_mode(
    mut blocks: Vec<Block>,
    compact: bool,
) -> std::io::Result<Vec<Block>> {
    if blocks.is_empty() {
        return Ok(blocks);
    }

    let keep = largest_fitting_prefix(blocks.len(), |n| {
        fits_wire_mode(
            &BorrowedPeerMsg::Blocks {
                blocks: &blocks[..n],
            },
            compact,
        )
    });

    if keep == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "single block exceeds the P2P message limit",
        ));
    }

    blocks.truncate(keep);
    Ok(blocks)
}

pub fn write_msg(stream: &mut TcpStream, msg: &PeerMsg) -> std::io::Result<()> {
    write_msg_mode(stream, msg, false)
}

/// [`write_msg`], in the compact spelling when the peer said it reads it.
pub fn write_msg_mode(stream: &mut TcpStream, msg: &PeerMsg, compact: bool) -> std::io::Result<()> {
    // Serialize completely inside the bounded buffer before touching the
    // socket. An oversized message therefore cannot leave a partial frame.
    let line = if compact {
        encode_wire_line_compact(msg)?
    } else {
        encode_wire_line(msg)?
    };
    stream.write_all(&line)?;
    stream.flush()?;
    Ok(())
}

/// Read one message, refusing anything larger than [`MAX_MESSAGE_BYTES`].
///
/// v4 used an unbounded `read_line`, so any peer could stream gigabytes into a
/// `String` and kill the node with an allocation failure (audit finding N-06).
pub fn read_msg(reader: &mut BufReader<TcpStream>) -> std::io::Result<PeerMsg> {
    let mut limited = reader.take(MAX_MESSAGE_BYTES as u64 + 1);
    let mut buf = Vec::with_capacity(4096);
    limited.read_until(b'\n', &mut buf)?;
    decode_frame(&buf)
}

/// [`read_msg`], but over at `deadline` however the bytes arrive.
///
/// A socket read timeout starts again with every byte, so a peer that sends
/// one now and then can keep a plain `read_msg` waiting for hours. After an
/// error the stream may stand in the middle of a message: do not read on.
pub fn read_msg_by(
    reader: &mut BufReader<TcpStream>,
    deadline: Instant,
) -> std::io::Result<PeerMsg> {
    let usual = reader.get_ref().read_timeout();
    let line = read_line_by(reader, deadline);
    if let Ok(usual) = usual {
        let _ = reader.get_ref().set_read_timeout(usual);
    }
    decode_frame(&line?)
}

fn read_line_by(reader: &mut BufReader<TcpStream>, deadline: Instant) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::with_capacity(4096);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        if reader.buffer().is_empty() {
            // macOS refuses this on a socket the peer has closed. What it
            // sent before is still there to be read, and no read blocks then.
            let _ = reader.get_ref().set_read_timeout(Some(left));
        }
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(std::io::ErrorKind::TimedOut.into())
            }
            Err(e) => return Err(e),
        };
        let end = chunk.iter().position(|b| *b == b'\n').map(|i| i + 1);
        // One byte more than allowed is enough to know that it is too long.
        let room = MAX_MESSAGE_BYTES + 1 - line.len();
        let take = end.unwrap_or(chunk.len()).min(room);
        let done = take == 0 || end.is_some() || take == room;
        line.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        if done {
            return Ok(line);
        }
    }
}

/// One line as read from the socket, newline included, to a message.
fn decode_frame(buf: &[u8]) -> std::io::Result<PeerMsg> {
    let n = buf.len();
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "peer closed",
        ));
    }
    if n > MAX_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("peer message exceeds {MAX_MESSAGE_BYTES} bytes — disconnecting"),
        ));
    }
    if buf.last() != Some(&b'\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message truncated or oversized",
        ));
    }

    let text = std::str::from_utf8(buf)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 message"))?;
    decode_wire_text(text.trim())
}

/// Parse one message in either spelling.
///
/// A compact line is turned back into plain JSON text and parsed straight
/// into the typed message: no generic tree, at most twice the line in memory,
/// and all compact decodes together stay within one shared budget.
pub fn decode_wire_text(text: &str) -> std::io::Result<PeerMsg> {
    if !text.contains("\"hex:") {
        return parse_message(text.as_bytes());
    }
    let _permit = DecodePermit::acquire(text.len().saturating_mul(3));
    parse_message(&expand_json(text.as_bytes())?)
}

/// Longest message that is neither blocks, nor a transaction, nor addresses.
/// All of them are a few hundred bytes.
const MAX_SMALL_MESSAGE_BYTES: usize = 64 * 1024;

/// Plain JSON to a message, using about as much memory as the message holds.
///
/// To read a tagged enum, serde keeps all of its fields in a generic form until
/// it has seen the tag: 32 bytes for every number, and byte arrays are written
/// as numbers. One frame of 4 MiB became a few hundred megabytes that way. So
/// the tag is read first, and everything that may be large straight into its
/// own type. What is accepted stays the same.
fn parse_message(json: &[u8]) -> std::io::Result<PeerMsg> {
    #[derive(Deserialize)]
    struct Tag {
        #[serde(rename = "type")]
        kind: String,
    }
    #[derive(Deserialize)]
    struct BlocksOnly {
        blocks: Vec<Block>,
    }
    #[derive(Deserialize)]
    struct BlockOnly {
        block: Block,
    }
    #[derive(Deserialize)]
    struct TxOnly {
        tx: Transaction,
    }
    #[derive(Deserialize)]
    struct PeersOnly {
        #[serde(deserialize_with = "first_addrs")]
        addrs: Vec<String>,
    }
    fn read<'a, T: Deserialize<'a>>(json: &'a [u8]) -> std::io::Result<T> {
        serde_json::from_slice(json).map_err(|e| wire_err(&e.to_string()))
    }

    Ok(match read::<Tag>(json)?.kind.as_str() {
        "blocks" => PeerMsg::Blocks {
            blocks: read::<BlocksOnly>(json)?.blocks,
        },
        "block" => PeerMsg::Block {
            block: read::<BlockOnly>(json)?.block,
        },
        "tx" => PeerMsg::Tx {
            tx: read::<TxOnly>(json)?.tx,
        },
        "peers" => PeerMsg::Peers {
            addrs: read::<PeersOnly>(json)?.addrs,
        },
        _ if json.len() > MAX_SMALL_MESSAGE_BYTES => {
            return Err(wire_err("peer message is longer than its kind can be"))
        }
        _ => read(json)?,
    })
}

/// The first [`MAX_PEERS_PER_MSG`] addresses. Nobody looks at more, and an
/// empty string takes eight times as much memory as it does on the wire.
fn first_addrs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    struct Few;
    impl<'de> serde::de::Visitor<'de> for Few {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of addresses")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut list: A,
        ) -> Result<Self::Value, A::Error> {
            let mut addrs = Vec::new();
            while addrs.len() < MAX_PEERS_PER_MSG {
                match list.next_element()? {
                    Some(addr) => addrs.push(addr),
                    None => return Ok(addrs),
                }
            }
            while list.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(addrs)
        }
    }
    d.deserialize_seq(Few)
}

/// Local Tor SOCKS by default. Opt out with `--proxy off`.
pub const DEFAULT_TOR_PROXY: &str = "127.0.0.1:9050";

/// The one switch for fail-closed outbound privacy: `NIGHTFALL_PRIVACY_LOCKDOWN`.
///
/// Off by default. When set, every outbound P2P connection must go through
/// SOCKS5 (no direct fallback when Tor is down), the direct HTTPS peer
/// directory is skipped, and Core's "check against nightfallcoin.org" is
/// refused. Unknown values enable rather than weaken protection: a typo must
/// not silently allow clearnet.
fn privacy_flag_enabled(raw: Option<&std::ffi::OsStr>) -> bool {
    let Some(value) = raw else {
        return false;
    };

    let value = value.to_string_lossy();

    !value.is_empty()
        && !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off"
        )
}

pub fn privacy_lockdown_enabled() -> bool {
    let value = std::env::var_os("NIGHTFALL_PRIVACY_LOCKDOWN");
    privacy_flag_enabled(value.as_deref())
}

pub fn connect_peer(addr: &str, timeout_ms: u64) -> std::io::Result<TcpStream> {
    connect_peer_via(addr, timeout_ms, None).map(|(s, _)| s)
}

/// Dial `addr`, optionally through SOCKS5.
///
/// Returns `(stream, used_tor)`. By default a clearnet destination falls back
/// to a direct connect when the proxy is down; under
/// [`privacy_lockdown_enabled`] it fails instead. `.onion` never falls back —
/// that would leak the name to DNS.
pub fn connect_peer_via(
    addr: &str,
    timeout_ms: u64,
    proxy: Option<&SocksProxy>,
) -> std::io::Result<(TcpStream, bool)> {
    connect_peer_via_policy(addr, timeout_ms, proxy, privacy_lockdown_enabled())
}

fn connect_peer_via_policy(
    addr: &str,
    timeout_ms: u64,
    proxy: Option<&SocksProxy>,
    require_proxy: bool,
) -> std::io::Result<(TcpStream, bool)> {
    if require_proxy && proxy.is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "outbound P2P requires SOCKS5; no proxy configured",
        ));
    }

    let onion = addr.contains(".onion");

    if let Some(p) = proxy {
        match p.connect(addr, timeout_ms) {
            Ok(s) => return Ok((s, true)),
            Err(e) if onion || require_proxy => {
                return Err(e);
            }
            Err(_) => {}
        }
    }

    if onion {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "onion destinations require SOCKS5",
        ));
    }

    Ok((connect_direct(addr, timeout_ms)?, false))
}

pub(crate) fn connect_direct(addr: &str, timeout_ms: u64) -> std::io::Result<TcpStream> {
    use std::net::ToSocketAddrs;

    // `TcpStream::connect` has no timeout of its own: a dead address waits
    // for the OS SYN retry (often more than a minute). The sync loop joins
    // every peer thread before the next round, so one hung connect used to
    // stall the whole network — the same class of fault as walking peers
    // sequentially, just hiding behind a thread.
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let mut last_err: Option<std::io::Error> = None;
    let mut any = false;
    for sock in addr.to_socket_addrs()? {
        any = true;
        match TcpStream::connect_timeout(&sock, timeout) {
            Ok(stream) => {
                stream.set_read_timeout(Some(timeout))?;
                stream.set_write_timeout(Some(timeout))?;
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            if any {
                std::io::ErrorKind::TimedOut
            } else {
                std::io::ErrorKind::NotFound
            },
            format!("{addr} did not accept a connection"),
        )
    }))
}

/// What the other end told us about itself once the handshake succeeded.
#[derive(Clone, Debug)]
pub struct PeerIntro {
    pub height: u64,
    pub tip: String,
    /// True when the peer discarded old block bodies. Such a peer is a fine
    /// relay and a useless source for initial block download.
    pub pruned: bool,
    /// Lowest height whose body the peer can still serve. 0 for an archive.
    pub first_height: u64,
    /// The peer reads the compact spelling (2.0).
    pub compact: bool,
}

impl PeerIntro {
    /// Can this peer answer for the whole chain?
    pub fn is_archive(&self) -> bool {
        !self.pruned && self.first_height == 0
    }
}

/// Longest wait for `HelloOk` on a socket without a read timeout of its own.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(120);

#[allow(clippy::too_many_arguments)]
pub fn handshake(
    stream: &mut TcpStream,
    network: NetworkId,
    genesis: Hash256,
    height: u64,
    tip: Hash256,
    listen_port: u16,
    pruned: bool,
    first_height: u64,
) -> std::io::Result<PeerIntro> {
    write_msg(
        stream,
        &PeerMsg::Hello {
            wire: WIRE_VERSION,
            network,
            genesis: genesis.to_hex(),
            height,
            tip: tip.to_hex(),
            agent: format!("nightfalld/{}", env!("CARGO_PKG_VERSION")),
            listen_port,
            pruned,
            first_height,
            compact: true,
        },
    )?;
    let mut reader = BufReader::new(stream.try_clone()?);
    // The answer as a whole gets the time a single read used to get.
    let limit = stream
        .read_timeout()
        .ok()
        .flatten()
        .unwrap_or(HANDSHAKE_LIMIT);
    match read_msg_by(&mut reader, Instant::now() + limit)? {
        PeerMsg::HelloOk {
            wire,
            network: net,
            genesis: g,
            height: h,
            tip: t,
            pruned: peer_pruned,
            first_height: peer_first,
            compact: peer_compact,
            ..
        } => {
            if wire != WIRE_VERSION {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "wire version mismatch — peer speaks v{wire}, we speak \
                         v{WIRE_VERSION}. One of us needs the current release \
                         from https://nightfallcoin.org"
                    ),
                ));
            }
            if net != network {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "network mismatch",
                ));
            }
            if g != genesis.to_hex() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "genesis mismatch",
                ));
            }
            Ok(PeerIntro {
                height: h,
                tip: t,
                pruned: peer_pruned,
                first_height: peer_first,
                compact: peer_compact,
            })
        }
        PeerMsg::Error { message } => Err(std::io::Error::other(message)),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "expected hello_ok",
        )),
    }
}

/// Most unrelated messages tolerated while waiting for one `Blocks` reply.
const MAX_INTERLEAVED: usize = 64;

pub fn request_blocks(
    stream: &mut TcpStream,
    from_height: u64,
    limit: usize,
) -> std::io::Result<Vec<Block>> {
    request_blocks_from(stream, from_height, limit, None)
}

/// [`request_blocks`], over at `deadline` however slowly the peer answers.
pub fn request_blocks_by(
    stream: &mut TcpStream,
    from_height: u64,
    limit: usize,
    deadline: Instant,
) -> std::io::Result<Vec<Block>> {
    request_blocks_from(stream, from_height, limit, Some(deadline))
}

fn request_blocks_from(
    stream: &mut TcpStream,
    from_height: u64,
    limit: usize,
    deadline: Option<Instant>,
) -> std::io::Result<Vec<Block>> {
    let target = limit.min(MAX_BLOCKS_PER_REQUEST);
    if target == 0 {
        return Ok(Vec::new());
    }

    let mut all = Vec::with_capacity(target);
    let mut next_height = from_height;

    // Preserve buffered frames between paginated requests.
    let mut reader = BufReader::new(stream.try_clone()?);

    while all.len() < target {
        let remaining = target - all.len();

        write_msg(
            stream,
            &PeerMsg::GetBlocks {
                from_height: next_height,
                limit: remaining,
            },
        )?;

        // Preserve v1.0.6 interleaved-message recovery.
        let mut received = None;

        for _ in 0..MAX_INTERLEAVED {
            let answer = match deadline {
                Some(at) => read_msg_by(&mut reader, at),
                None => read_msg(&mut reader),
            };
            match answer {
                Ok(PeerMsg::Blocks { blocks }) => {
                    received = Some(blocks);
                    break;
                }
                Ok(PeerMsg::Error { message }) => {
                    return Err(std::io::Error::other(message));
                }
                Ok(_) => continue,
                Err(e) if is_unparseable_line(&e) => continue,
                Err(e) => return Err(e),
            }
        }

        let batch = received.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "expected blocks")
        })?;

        if batch.is_empty() {
            break;
        }

        if batch.len() > remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "peer returned more blocks than requested",
            ));
        }

        for (offset, block) in batch.iter().enumerate() {
            let expected = next_height.checked_add(offset as u64).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "block response height overflow",
                )
            })?;

            if block.header.height.0 != expected {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "unexpected block height {}, expected {expected}",
                        block.header.height.0,
                    ),
                ));
            }
        }

        let count = batch.len();
        all.extend(batch);

        if all.len() >= target {
            break;
        }

        next_height = match next_height.checked_add(count as u64) {
            Some(v) => v,
            None => break,
        };
    }

    Ok(all)
}

/// A complete line that is not a message we understand — as opposed to a
/// closed, truncated or oversized stream, which must still fail.
fn is_unparseable_line(e: &std::io::Error) -> bool {
    if e.kind() != std::io::ErrorKind::InvalidData {
        return false;
    }
    let text = e.to_string();
    !(text.contains("exceeds") || text.contains("truncated") || text.contains("non-utf8"))
}

pub fn broadcast_block(stream: &mut TcpStream, block: &Block) -> std::io::Result<()> {
    broadcast_block_mode(stream, block, false)
}

pub fn broadcast_block_mode(
    stream: &mut TcpStream,
    block: &Block,
    compact: bool,
) -> std::io::Result<()> {
    write_msg_mode(
        stream,
        &PeerMsg::InvBlock {
            hash: block.hash().to_hex(),
            height: block.header.height.0,
        },
        compact,
    )?;
    write_msg_mode(
        stream,
        &PeerMsg::Block {
            block: block.clone(),
        },
        compact,
    )
}

pub fn broadcast_tx(stream: &mut TcpStream, tx: &Transaction) -> std::io::Result<()> {
    broadcast_tx_mode(stream, tx, false)
}

pub fn broadcast_tx_mode(
    stream: &mut TcpStream,
    tx: &Transaction,
    compact: bool,
) -> std::io::Result<()> {
    write_msg_mode(stream, &PeerMsg::Tx { tx: tx.clone() }, compact)
}

#[cfg(test)]
mod compact_wire_tests {
    use super::*;

    fn sample_block() -> Block {
        let mut chain = nightfall_consensus::Chain::new_fair(NetworkId::Devnet).unwrap();
        let who = nightfall_crypto::WalletKeys::generate().address();
        chain.mine_block(&who, vec![], 1_800_000_000).unwrap()
    }

    #[test]
    fn a_block_round_trips_in_both_spellings_and_compact_is_smaller() {
        let msg = PeerMsg::Block {
            block: sample_block(),
        };
        let plain = encode_wire_line(&msg).unwrap();
        let compact = encode_wire_line_compact(&msg).unwrap();
        assert!(
            compact.len() * 10 < plain.len() * 7,
            "{} vs {}",
            compact.len(),
            plain.len()
        );
        for line in [&plain, &compact] {
            let text = std::str::from_utf8(line).unwrap().trim();
            let back = decode_wire_text(text).unwrap();
            assert_eq!(
                serde_json::to_vec(&back).unwrap(),
                serde_json::to_vec(&msg).unwrap(),
                "a message must read back exactly"
            );
        }
    }

    #[test]
    fn short_arrays_and_ordinary_strings_are_left_alone() {
        let msg = PeerMsg::Peers {
            addrs: vec!["1.2.3.4:17891".into()],
        };
        let as_value = |line: Vec<u8>| serde_json::from_slice::<serde_json::Value>(&line).unwrap();
        assert_eq!(
            as_value(encode_wire_line_compact(&msg).unwrap()),
            as_value(encode_wire_line(&msg).unwrap())
        );
    }

    #[test]
    fn a_real_string_that_starts_with_hex_survives_both_ways() {
        let msg = PeerMsg::Error {
            message: "hex:00112233445566778899aabbccddeeff".into(),
        };
        let line = encode_wire_line_compact(&msg).unwrap();
        let text = std::str::from_utf8(&line).unwrap().trim();
        assert!(!text.contains("\"hex:"), "{text}");
        match decode_wire_text(text).unwrap() {
            PeerMsg::Error { message } => {
                assert_eq!(message, "hex:00112233445566778899aabbccddeeff")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_text_rewrite_matches_the_2_0_0_tree_rewrite() {
        // What 2.0.0 nodes send must still read, and what we send must read
        // on 2.0.0: both spell the same arrays the same way.
        let msg = PeerMsg::Block {
            block: sample_block(),
        };
        let ours: serde_json::Value =
            serde_json::from_slice(&encode_wire_line_compact(&msg).unwrap()).unwrap();
        let mut theirs = serde_json::to_value(&msg).unwrap();
        fn tree_compact(v: &mut serde_json::Value) {
            use serde_json::Value;
            match v {
                Value::Array(items) => {
                    let bytes: Option<Vec<u8>> = (items.len() >= COMPACT_MIN_LEN)
                        .then(|| {
                            items
                                .iter()
                                .map(|x| x.as_u64().filter(|n| *n <= 255).map(|n| n as u8))
                                .collect()
                        })
                        .flatten();
                    match bytes {
                        Some(b) => *v = Value::String(format!("hex:{}", hex::encode(b))),
                        None => items.iter_mut().for_each(tree_compact),
                    }
                }
                Value::Object(map) => map.values_mut().for_each(tree_compact),
                _ => {}
            }
        }
        tree_compact(&mut theirs);
        assert_eq!(ours, theirs);
        let back = decode_wire_text(&serde_json::to_string(&theirs).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_vec(&back).unwrap(),
            serde_json::to_vec(&msg).unwrap()
        );
    }

    #[test]
    fn expansion_is_bounded_and_strict() {
        // Uppercase hex reads, odd length and junk do not.
        let up = r#"{"type":"error","message":"x","extra":"hex:FF00"}"#;
        assert!(expand_json(up.as_bytes()).is_ok());
        assert!(expand_json(br#""hex:abc""#).is_err());
        assert!(expand_json(br#""hex:zz""#).is_err());
        assert!(expand_json(br#""unterminated"#).is_err());
        // Worst case: a full frame of hex digits stays inside the budget.
        let digits = (MAX_MESSAGE_BYTES - 8) & !1;
        let mut huge = Vec::from(&b"\"hex:"[..]);
        huge.resize(5 + digits, b'f');
        huge.push(b'"');
        let out = expand_json(&huge).unwrap();
        assert!(out.len() <= MAX_EXPANDED_BYTES);
    }

    #[test]
    fn a_block_that_only_fits_compact_is_served_to_a_compact_peer() {
        // A page built from copies of a real block: find a count that fits
        // compact but not plain, and check both spellings decide correctly.
        let block = sample_block();
        let plain_one = encode_wire_line(&PeerMsg::Blocks {
            blocks: vec![block.clone()],
        })
        .unwrap()
        .len();
        let n = MAX_MESSAGE_BYTES / plain_one + 8;
        let blocks = vec![block; n];
        let plain = fit_blocks_response(blocks.clone()).unwrap();
        let compact = fit_blocks_response_mode(blocks, true).unwrap();
        assert!(plain.len() < n);
        assert!(compact.len() > plain.len());
        assert!(encode_wire_line_compact(&PeerMsg::Blocks { blocks: compact }).is_ok());
    }

    #[test]
    fn a_malformed_compact_array_is_refused_not_guessed() {
        let text =
            r#"{"type":"tx","tx":{"version":1,"inputs":[],"outputs":[],"kernels":"hex:zz"}}"#;
        assert!(decode_wire_text(text).is_err());
    }
}

#[cfg(test)]
mod directory_tests {
    use super::*;

    #[test]
    fn seeds_and_public_ips_are_publishable() {
        assert!(is_directory_addr("seed.nightfallcoin.org:17891"));
        assert!(is_directory_addr("8.8.8.8:17891"));
        assert!(is_directory_addr("[2001:4860:4860::8888]:17891"));
    }

    #[test]
    fn private_onion_and_garbage_are_not() {
        assert!(!is_directory_addr("127.0.0.1:17891"));
        assert!(!is_directory_addr("10.0.0.1:17891"));
        assert!(!is_directory_addr("192.168.1.9:17891"));
        assert!(!is_directory_addr("100.64.1.1:17891"));
        assert!(!is_directory_addr("abcd.onion:17891"));
        assert!(!is_directory_addr("no-port"));
        assert!(!is_directory_addr(""));
    }

    #[test]
    fn reserved_ipv6_is_not_advertised() {
        for addr in [
            "[::1]:17891",
            "[::]:17891",
            "[fe80::1]:17891",
            "[febf::1]:17891",
            "[fec0::1]:17891",
            "[2001:db8::1]:17891",
            "[fd12:3456::1]:17891",
            "[::ffff:127.0.0.1]:17891",
            "[::ffff:192.168.1.7]:17891",
            "[::ffff:100.64.1.2]:17891",
        ] {
            assert!(!is_directory_addr(addr), "published reserved {addr}");
        }
        for addr in ["[2001:4860:4860::8888]:17891", "[::ffff:8.8.8.8]:17891"] {
            assert!(is_directory_addr(addr), "blocked public {addr}");
        }
    }

    #[test]
    fn outbound_wire_encoding_rejects_oversized_messages() {
        let msg = PeerMsg::Error {
            message: "x".repeat(MAX_MESSAGE_BYTES),
        };

        let err = encode_wire_line(&msg).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn fitting_prefix_search_returns_largest_valid_prefix() {
        assert_eq!(largest_fitting_prefix(128, |n| n <= 37), 37);
        assert_eq!(largest_fitting_prefix(128, |_| true), 128);
        assert_eq!(largest_fitting_prefix(128, |_| false), 0);
    }

    #[test]
    fn empty_blocks_response_remains_empty() {
        assert!(fit_blocks_response(Vec::new()).unwrap().is_empty());
    }
}

#[cfg(test)]
mod interleave_tests {
    use super::*;
    use std::net::TcpListener;

    /// Issue #40: unsolicited session traffic arrives before the reply.
    #[test]
    fn a_blocks_reply_is_found_behind_unrelated_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            // Wait for the request, then answer the way a real node's session
            // can: address book, status probe, half a line, then the reply.
            let request = read_msg(&mut reader).unwrap();
            assert!(matches!(request, PeerMsg::GetBlocks { from_height: 7, .. }));
            write_msg(
                &mut sock,
                &PeerMsg::Peers {
                    addrs: vec!["1.2.3.4:17891".into()],
                },
            )
            .unwrap();
            write_msg(&mut sock, &PeerMsg::GetStatus).unwrap();
            sock.write_all(b"\"tail of a line\"}\n").unwrap();
            write_msg(&mut sock, &PeerMsg::Blocks { blocks: vec![] }).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let blocks = request_blocks(&mut client, 7, 1).unwrap();
        assert!(blocks.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn a_closed_stream_still_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let _ = read_msg(&mut reader);
            drop(sock);
        });
        let mut client = TcpStream::connect(addr).unwrap();
        assert!(request_blocks(&mut client, 7, 1).is_err());
        server.join().unwrap();
    }
}

#[cfg(test)]
mod proxy_fail_closed_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn strict_without_proxy_never_reaches_target() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let addr = target.local_addr().unwrap().to_string();

        let err = connect_peer_via_policy(&addr, 300, None, true).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn dead_proxy_never_triggers_strict_fallback() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let addr = target.local_addr().unwrap().to_string();

        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = SocksProxy::parse(&dead.local_addr().unwrap().to_string()).unwrap();
        drop(dead);

        assert!(connect_peer_via_policy(&addr, 300, Some(&proxy), true).is_err());
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn legacy_mode_retains_explicit_fallback() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = target.local_addr().unwrap().to_string();

        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = SocksProxy::parse(&dead.local_addr().unwrap().to_string()).unwrap();
        drop(dead);

        let (_stream, used_tor) = connect_peer_via_policy(&addr, 300, Some(&proxy), false).unwrap();

        assert!(!used_tor);
        target.accept().unwrap();
    }

    #[test]
    fn strict_live_proxy_uses_socks() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = SocksProxy::parse(&listener.local_addr().unwrap().to_string()).unwrap();

        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();

            let mut greeting = [0u8; 3];
            socket.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).unwrap();

            let mut header = [0u8; 4];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(header, [5, 1, 0, 3]);

            let mut len = [0u8; 1];
            socket.read_exact(&mut len).unwrap();

            let mut rest = vec![0u8; len[0] as usize + 2];
            socket.read_exact(&mut rest).unwrap();

            assert_eq!(&rest[..len[0] as usize], b"seed.example");

            socket.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
        });

        let (stream, used_tor) =
            connect_peer_via_policy("seed.example:17891", 2_000, Some(&proxy), true).unwrap();

        assert!(used_tor);
        drop(stream);
        server.join().unwrap();
    }

    #[test]
    fn strict_connect_rejection_never_dials_target() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let addr = target.local_addr().unwrap().to_string();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = SocksProxy::parse(&listener.local_addr().unwrap().to_string()).unwrap();

        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();

            let mut greeting = [0u8; 3];
            socket.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).unwrap();

            let mut header = [0u8; 4];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(header, [5, 1, 0, 1]);

            let mut tail = [0u8; 6];
            socket.read_exact(&mut tail).unwrap();

            socket.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
        });

        assert!(connect_peer_via_policy(&addr, 2_000, Some(&proxy), true).is_err());
        server.join().unwrap();

        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn onion_never_uses_clearnet() {
        assert!(connect_peer_via_policy("example.onion:17891", 300, None, false,).is_err());
    }
}

#[cfg(test)]
mod sovereign_privacy_lockdown_tests {
    use super::privacy_flag_enabled;
    use std::ffi::OsStr;

    #[test]
    fn opt_in_is_fail_closed_for_unknown_values() {
        assert!(!privacy_flag_enabled(None));

        for text in ["", "0", "false", "FALSE", " off "] {
            assert!(!privacy_flag_enabled(Some(OsStr::new(text))), "{text}");
        }

        for text in ["1", "true", "on", "typo", " ", "2"] {
            assert!(privacy_flag_enabled(Some(OsStr::new(text))), "{text}");
        }
    }
}
