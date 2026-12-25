//! Local JSON-RPC over TCP (newline-delimited JSON) for wallets.
//!
//! The RPC has **no authentication**, so it must never listen on a public
//! interface. v4 documented "run on localhost only" but did not enforce it —
//! a single mistyped `--rpc-listen` exposed full wallet control to the
//! internet. Binding a non-loopback address now requires an explicit opt-in.

use crate::runtime::{SharedState, Shutdown, Workers};
use nightfall_ledger::Transaction;
use nightfall_storage::now_unix;
use nightfall_types::{Amount, MAX_MESSAGE_BYTES, MAX_SUPPLY_NIGHT, TICKER};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
#[cfg(test)]
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
pub(crate) struct RpcReq {
    pub(crate) method: String,
    #[serde(default)]
    pub(crate) params: serde_json::Value,
    #[serde(default)]
    pub(crate) id: serde_json::Value,
    /// The RPC token, when the node requires one (`NF_RPC_TOKEN`).
    #[serde(default)]
    pub(crate) auth: Option<String>,
}

/// Approximate wire bytes one `get_blocks` reply may carry.
const RPC_GET_BLOCKS_BUDGET: usize = 1024 * 1024;

/// Shortest token accepted from `NF_RPC_TOKEN`.
const MIN_RPC_TOKEN_LEN: usize = 32;

/// The token every RPC request must carry, if any.
///
/// A loopback RPC needs none unless the operator sets one. A non-loopback RPC
/// needs `NF_ALLOW_PUBLIC_RPC=1` *and* a token of at least 32 characters:
/// until 2.0.1 the escape hatch opened the unauthenticated RPC — mining,
/// payments, bulk block reads — to whoever could reach the port (NF-2026-009).
fn rpc_token_for(addr: &str) -> Result<Option<String>, String> {
    rpc_token_policy(
        addr,
        std::env::var("NF_ALLOW_PUBLIC_RPC").is_ok(),
        std::env::var("NF_RPC_TOKEN").ok(),
    )
}

fn rpc_token_policy(
    addr: &str,
    allow_public: bool,
    token: Option<String>,
) -> Result<Option<String>, String> {
    let token = token.filter(|t| !t.is_empty());
    if let Some(t) = &token {
        if t.chars().count() < MIN_RPC_TOKEN_LEN {
            return Err(format!(
                "NF_RPC_TOKEN must be at least {MIN_RPC_TOKEN_LEN} characters"
            ));
        }
    }
    if is_loopback_addr(addr) {
        return Ok(token);
    }
    if !allow_public {
        return Err(format!(
            "refusing to bind RPC to non-loopback address {addr}. Use 127.0.0.1, or set \
             NF_ALLOW_PUBLIC_RPC=1 together with NF_RPC_TOKEN (32+ characters); every \
             request must then carry \"auth\": \"<token>\""
        ));
    }
    match token {
        Some(t) => Ok(Some(t)),
        None => Err(format!(
            "NF_ALLOW_PUBLIC_RPC needs NF_RPC_TOKEN (32+ characters) since 2.0.1; \
             refusing to bind an unauthenticated RPC to {addr}"
        )),
    }
}

fn token_matches(expected: &str, given: Option<&str>) -> bool {
    use subtle::ConstantTimeEq;
    let Some(given) = given else {
        return false;
    };
    let (a, b) = (expected.as_bytes(), given.as_bytes());
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

#[derive(Debug, Serialize)]
pub(crate) struct RpcRes {
    result: Option<serde_json::Value>,
    error: Option<String>,
    id: serde_json::Value,
}

fn ok(result: serde_json::Value, id: serde_json::Value) -> RpcRes {
    RpcRes {
        result: Some(result),
        error: None,
        id,
    }
}

fn err(message: impl Into<String>, id: serde_json::Value) -> RpcRes {
    RpcRes {
        result: None,
        error: Some(message.into()),
        id,
    }
}

/// Is this address safe to expose an unauthenticated RPC on?
pub fn is_loopback_addr(addr: &str) -> bool {
    addr.parse::<SocketAddr>()
        .map(|s| match s.ip() {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => v6.is_loopback(),
        })
        .unwrap_or(false)
}

// Bound RPC worker resources without changing consensus or authentication.
// Memory, thread and wall-clock bounds belong at the accept/read boundary.
// This is process protection, not consensus validation or RPC authentication.
const MAX_RPC_CONNECTIONS: usize = 32;
const MAX_RPC_STREAMS: usize = 8;
const RPC_FRAME_BUDGET: Duration = Duration::from_secs(10);
const RPC_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RPC_CONNECTION_LIFETIME: Duration = Duration::from_secs(600);

struct RpcSlot(Arc<AtomicUsize>);
impl Drop for RpcSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn reserve(counter: &Arc<AtomicUsize>, limit: usize) -> Option<RpcSlot> {
    let mut current = counter.load(Ordering::Acquire);

    loop {
        if current >= limit {
            return None;
        }

        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                return Some(RpcSlot(Arc::clone(counter)));
            }
            Err(actual) => current = actual,
        }
    }
}

// A read_timeout alone is insufficient: an attacker could drip one byte
// before each timeout. This function enforces a deadline across the ENTIRE
// line while preserving already-buffered pipelined frames.
fn read_rpc_frame(reader: &mut BufReader<TcpStream>) -> io::Result<Option<Vec<u8>>> {
    read_rpc_frame_with_budget(reader, RPC_FRAME_BUDGET)
}

fn read_rpc_frame_with_budget(
    reader: &mut BufReader<TcpStream>,
    budget: Duration,
) -> io::Result<Option<Vec<u8>>> {
    read_rpc_frame_with_limits(reader, budget, RPC_IDLE_TIMEOUT)
}

// Wait for a first byte under a separate idle budget. Once a frame begins,
// its absolute deadline cannot be extended by slowly trickling more bytes.
// BufReader may already contain the next pipelined request.
fn read_rpc_frame_with_limits(
    reader: &mut BufReader<TcpStream>,
    budget: Duration,
    idle_timeout: Duration,
) -> io::Result<Option<Vec<u8>>> {
    let mut deadline: Option<Instant> = None;
    let mut frame = Vec::with_capacity(1024);

    loop {
        let timeout = match deadline {
            Some(end) => {
                let remaining = end.saturating_duration_since(Instant::now());

                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "RPC frame deadline",
                    ));
                }
                remaining
            }
            None => idle_timeout,
        };

        reader
            .get_mut()
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;

        let (used, complete) = {
            let available = match reader.fill_buf() {
                Ok(data) => data,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        if deadline.is_some() {
                            "RPC frame deadline"
                        } else {
                            "RPC idle timeout"
                        },
                    ));
                }
                Err(e) => return Err(e),
            };

            if available.is_empty() {
                return if frame.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated RPC frame",
                    ))
                };
            }

            if let Some(end) = deadline {
                if Instant::now() >= end {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "RPC frame deadline",
                    ));
                }
            } else {
                deadline = Some(Instant::now() + budget);
            }

            let used = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(available.len(), |i| i + 1);

            if frame.len().saturating_add(used) > MAX_MESSAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request too large",
                ));
            }

            frame.extend_from_slice(&available[..used]);
            (used, frame.last() == Some(&b'\n'))
        };

        reader.consume(used);

        if complete {
            return Ok(Some(frame));
        }
    }
}

pub(crate) fn spawn_rpc(
    addr: String,
    state: SharedState,
    shutdown: Arc<Shutdown>,
    workers: Arc<Workers>,
) {
    let token = match rpc_token_for(&addr) {
        Ok(t) => t.map(Arc::new),
        Err(e) => {
            tracing::error!("{e}");
            return;
        }
    };

    let active = Arc::new(AtomicUsize::new(0));
    let subscriptions = Arc::new(AtomicUsize::new(0));
    let client_workers = Arc::clone(&workers);
    workers.spawn(move || {
        let listener = match TcpListener::bind(&addr) {
            Ok(l) => l,
            Err(e) => {
                tracing::error!("rpc bind {addr}: {e}");
                return;
            }
        };
        if let Err(e) = listener.set_nonblocking(true) {
            tracing::error!("rpc listener nonblocking {addr}: {e}");
            return;
        }
        tracing::info!("rpc listening on {addr}");
        while !shutdown.is_requested() {
            match listener.accept() {
                Ok((stream, _)) => {
                    if shutdown.is_requested() {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                    // Preserve the upstream connection cap: untrusted peers
                    // must not spawn an unbounded number of worker threads.
                    let Some(slot) = reserve(&active, MAX_RPC_CONNECTIONS) else {
                        drop(stream);
                        continue;
                    };
                    let st = Arc::clone(&state);
                    let stream_budget = Arc::clone(&subscriptions);
                    let stop = Arc::clone(&shutdown);
                    let workers = Arc::clone(&client_workers);
                    let token = token.clone();
                    workers.spawn(move || {
                        let _slot = slot;
                        if let Err(e) = handle_client(stream, st, stream_budget, stop, token) {
                            tracing::debug!("rpc client: {e}");
                        }
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if shutdown.wait_timeout(Duration::from_millis(100)) {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!("rpc accept: {e}");
                    if shutdown.wait_timeout(Duration::from_millis(100)) {
                        break;
                    }
                }
            }
        }
    });
}

fn handle_client(
    stream: TcpStream,
    state: SharedState,
    subscriptions: Arc<AtomicUsize>,
    shutdown: Arc<Shutdown>,
    token: Option<Arc<String>>,
) -> anyhow::Result<()> {
    if shutdown.is_requested() {
        return Ok(());
    }
    let _pending_socket = shutdown.track_socket(&stream)?;

    // Normalize accepted sockets on macOS.
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(RPC_FRAME_BUDGET))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    // Preserve absolute frame and connection lifetime bounds.
    let deadline = Instant::now() + RPC_CONNECTION_LIFETIME;

    loop {
        if shutdown.is_requested() || Instant::now() >= deadline {
            break;
        }
        let buf = match read_rpc_frame(&mut reader) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let res = err("request too large", json!(null));
                writeln!(writer, "{}", serde_json::to_string(&res)?)?;
                break;
            }
            Err(_e) if shutdown.is_requested() => break,
            Err(e) => return Err(e.into()),
        };
        if shutdown.is_requested() {
            break;
        }
        let text = String::from_utf8_lossy(&buf);
        let req: RpcReq = match serde_json::from_str(text.trim()) {
            Ok(r) => r,
            Err(e) => {
                // Close on the first line that is not a request. Skipping it
                // let a browser's cross-site text/plain POST reach the RPC:
                // the HTTP request line and headers were each refused, then
                // the body ran as a request (audit NF-M-03).
                let res = err(format!("bad json: {e}"), json!(null));
                writeln!(writer, "{}", serde_json::to_string(&res)?)?;
                break;
            }
        };
        if let Some(t) = &token {
            if !token_matches(t, req.auth.as_deref()) {
                let res = err("unauthorized", req.id.clone());
                writeln!(writer, "{}", serde_json::to_string(&res)?)?;
                break;
            }
        }
        if req.method == "scan_subscribe" {
            // Preserve the independent subscription budget.
            let Some(_stream_slot) = reserve(&subscriptions, MAX_RPC_STREAMS) else {
                let res = err("too many RPC subscriptions", req.id.clone());
                writeln!(writer, "{}", serde_json::to_string(&res)?)?;
                break;
            };
            handle_scan_subscribe(&req, &state, &mut writer, &shutdown)?;
            break;
        }
        let res = dispatch(&req, &state);
        writeln!(writer, "{}", serde_json::to_string(&res)?)?;
    }
    Ok(())
}

pub(crate) fn dispatch(req: &RpcReq, state: &SharedState) -> RpcRes {
    let id = req.id.clone();

    match req.method.as_str() {
        "status" => {
            let mut g = state.lock().unwrap();
            // Peers connected now or in the last 30 minutes; see
            // `NodeInner::recent_peer_versions`.
            let now = nightfall_storage::now_unix();
            let peer_versions = g.recent_peer_versions(now);
            let reachable_nodes = g.reachable_node_count(now);
            let loading = g.loading;
            let chain = &g.chain;
            let supply_ok = !loading && chain.verify_supply().is_ok();
            let blocks = if loading {
                g.preview_blocks
            } else {
                chain.block_count()
            };
            let tip = if loading && !g.preview_tip.is_empty() {
                g.preview_tip.clone()
            } else {
                chain.tip_hash().to_hex()
            };
            let tip_height = if loading {
                g.preview_blocks.saturating_sub(1)
            } else {
                chain.tip_height().map(|h| h.0).unwrap_or(0)
            };
            // Keep the historical counters outside the large JSON macro so
            // expanding status stays below the compiler's recursion limit.
            let counts_known = !g.store.checkpoint_counts_unknown();
            let kernels = counts_known.then_some(chain.ledger.kernels.count);
            let tx_count = counts_known.then_some(chain.ledger.tx_count);
            let mut status = json!({
                "network": chain.network.as_str(),
                "protocol_version": nightfall_types::PROTOCOL_VERSION,
                "blocks": blocks,
                "tip_height": tip_height,
                "tip": tip,
                "genesis": chain.genesis_hash.to_hex(),
                "difficulty": chain.next_difficulty(),
                "total_work": chain.total_work.to_string(),
                "minted": chain.ledger.supply.total_minted_darks,
                "burned_fees": chain.ledger.supply.total_burned_darks,
                "circulating": chain.ledger.supply.circulating(),
                "utxos": chain.ledger.utxos.len(),
                "utxo_root": chain.committed_utxo_root().to_hex(),
                "supply_invariant_ok": supply_ok,
                "mempool": g.mempool.len(),
                "peers": g.sessions.len(),
                "known_peers": g.peer_addrs.len(),
                "live_peers": g.sessions.len(),
                "wire_version": nightfall_types::WIRE_VERSION,
                "peer_versions": peer_versions,
                "max_supply": MAX_SUPPLY_NIGHT,
                "ticker": TICKER,
                "tor_proxy": g.proxy.is_some()
                    && g.last_tor_ok.load(std::sync::atomic::Ordering::Relaxed),
                "dandelion": true,
                "loading": loading,
                "last_dial_error": g.last_dial_error,
                // Headless miners poll this. The GUI already had the
                // same three numbers via StatusSnap; leaving them off
                // the RPC meant a nightfalld box had no official way
                // to see whether it was hashing.
                "mining": g.mining_enabled.load(Ordering::SeqCst),
                "hashes_total": g.hashes_total.load(Ordering::Relaxed),
                "blocks_found": g.blocks_found.load(Ordering::Relaxed),
                "tip_time": if loading {
                    0
                } else {
                    chain
                        .headers
                        .last()
                        .map(|h| h.timestamp_unix)
                        .or_else(|| {
                            chain.blocks.last().map(|b| b.header.timestamp_unix)
                        })
                        .unwrap_or(0)
                },
                "stalled_on_fork": g.stalled_on_fork.load(Ordering::SeqCst),
                "reorg_in_flight": g.reorg_in_flight.load(Ordering::SeqCst),
                "best_peer_height": g.best_peer_height,
                "fork_rewind": g.fork_rewind.load(Ordering::Relaxed),
                // Our chain is proven to be a branch the network left and
                // this node cannot leave by itself. Only a resync helps.
                "dead_branch": g.on_dead_branch(),
                // Blocks at our tip that no peer was seen to have.
                "unconfirmed_blocks": if loading { 0 } else { g.unconfirmed_blocks() },
                "hashrate": if g.mining_enabled.load(Ordering::SeqCst) {
                    g.hashrate_hps.load(Ordering::Relaxed)
                } else {
                    0
                },
                "mining_threads": g.mining_threads.load(Ordering::Relaxed),
                // Why a switched-on miner is producing nothing. Until
                // 0.8.4 "mining: true, hashrate: 0" had three different
                // causes and looked the same from outside.
                "mining_idle": match g.mining_idle_reason.load(Ordering::Relaxed) {
                    1 => "waiting for network synchronization",
                    2 => "no template",
                    crate::runtime::IDLE_DEAD_BRANCH => "dead branch, resync needed",
                    crate::runtime::IDLE_SOLO_RUN => "no peer has the last blocks mined here",
                    _ => "",
                },
                "pruned": chain.is_pruned(),
                "prune_height": chain.first_height,
            });
            status["reachable_nodes"] = json!(reachable_nodes);
            status["kernels"] = json!(kernels);
            status["tx_count"] = json!(tx_count);
            ok(status, id)
        }

        "peers" => {
            let g = state.lock().unwrap();
            ok(
                json!({
                    "peers": g.publishable_peers(),
                    "genesis": g.chain.genesis_hash.to_hex(),
                }),
                id,
            )
        }

        "verify_supply" => {
            let g = state.lock().unwrap();
            match g.chain.verify_supply() {
                Ok(()) => ok(
                    json!({
                        "ok": true,
                        "circulating_darks": g.chain.ledger.supply.circulating(),
                        "circulating": Amount(g.chain.ledger.supply.circulating()).to_string(),
                    }),
                    id,
                ),
                Err(e) => err(e.to_string(), id),
            }
        }

        "get_utxo_root" => {
            let g = state.lock().unwrap();
            ok(
                json!({
                    "utxo_root": g.chain.committed_utxo_root().to_hex(),
                    "kernel_sum": g.chain.ledger.kernel_sum().to_hex(),
                    "blocks": g.chain.block_count(),
                }),
                id,
            )
        }

        "submit_tx" => {
            if state.lock().map(|g| g.loading).unwrap_or(false) {
                return err("chain is still loading from disk", id);
            }
            let raw = req.params.get("tx").cloned().unwrap_or(json!(null));
            let tx: Transaction = match serde_json::from_value(raw) {
                Ok(t) => t,
                Err(e) => return err(format!("tx decode: {e}"), id),
            };
            // Proofs are verified without the node lock (NF-2026-003).
            match crate::runtime::submit_tx_unlocked(state, tx) {
                Ok(txid) => ok(json!({ "txid": txid, "accepted": true }), id),
                Err(e) => err(e, id),
            }
        }

        // Everything a wallet needs to find its own coins, and nothing else.
        //
        // A block is dominated by Bulletproofs: ~672 bytes per output, and the
        // scanner never looks at them — it computes an ECDH against the
        // ephemeral key and compares the result to the one-time key. Stripping
        // the proofs and the kernels cuts the wire cost by roughly 5x, which
        // on a phone is the difference between a sync people tolerate and one
        // they do not.
        //
        // The client asks for height ranges, never for a named commitment.
        // Asking "do you have this output" would tell the node exactly which
        // output is yours and throw away the privacy that scanning locally
        // buys in the first place. There is deliberately no such method.
        //
        // Trust: this returns what the node believes. A wallet on a phone
        // cannot check the proof of work — Argon2id at 32 MiB per hash is not
        // a thing a battery does — so a hostile node can show a payment that
        // does not exist. It cannot spend anything, because the seed never
        // leaves the device. Point the wallet at your own node.
        "scan_feed" => {
            if state.lock().map(|g| g.loading).unwrap_or(false) {
                return err("chain is still loading from disk", id);
            }
            let from = req.params.get("from").and_then(|v| v.as_u64()).unwrap_or(0);
            let limit = req
                .params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(256)
                .clamp(1, 1_024) as usize;
            ok(scan_feed_snapshot(state, from, limit), id)
        }

        "get_blocks" => {
            let from = req.params.get("from").and_then(|v| v.as_u64()).unwrap_or(0);
            let limit = req
                .params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(128)
                .min(nightfall_p2p::MAX_BLOCKS_PER_REQUEST as u64) as usize;
            // Copy about one megabyte of blocks under the lock and build the
            // reply without it. Converting up to 128 full bodies into a JSON
            // tree while holding the lock let one caller stall the node and
            // allocate hundreds of megabytes (NF-2026-004). At least one
            // block is always returned, so paging never stalls.
            let blocks = {
                let g = state.lock().unwrap();
                if from < g.chain.first_height {
                    return err(
                        format!(
                            "this node is pruned; bodies start at height {}",
                            g.chain.first_height
                        ),
                        id,
                    );
                }
                let mut bytes = 0usize;
                let mut page = Vec::new();
                let skip = (from - g.chain.first_height) as usize;
                for block in g.chain.blocks.iter().skip(skip).take(limit) {
                    bytes += crate::runtime::approx_wire_bytes(block);
                    if !page.is_empty() && bytes > RPC_GET_BLOCKS_BUDGET {
                        break;
                    }
                    page.push(block.clone());
                }
                page
            };
            match serde_json::to_value(blocks) {
                Ok(v) => ok(v, id),
                Err(e) => err(e.to_string(), id),
            }
        }

        // Block headers plus the three counts an observer can legitimately
        // see. Everything here is already public in the block: the amounts
        // stay in their commitments, the outputs stay unlinkable, and no
        // address exists on the chain to reveal in the first place.
        //
        // Separate from `get_blocks` on purpose. `get_blocks` ships full
        // bodies with range proofs — megabytes, and useless to a browser.
        // This is the shape a chain view actually wants, and it is small
        // enough to be safe on the public light API.
        "get_headers" => {
            const MAX_HEADERS: usize = 512;
            let g = state.lock().unwrap();
            let tip = g.chain.tip_height().map(|h| h.0).unwrap_or(0);
            let limit = req
                .params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .clamp(1, MAX_HEADERS as u64) as usize;
            // No `from` means "the newest ones", which is what a viewer opens
            // with and what saves it a round trip to learn the tip first.
            let from = match req.params.get("from").and_then(|v| v.as_u64()) {
                Some(f) => f,
                None => tip.saturating_sub(limit as u64 - 1),
            };
            let from = from.max(g.chain.first_height);

            let mut out = Vec::with_capacity(limit);
            for b in g.chain.blocks_from(from, limit) {
                out.push(json!({
                    "height": b.header.height.0,
                    "hash": b.hash().to_hex(),
                    "prev_hash": b.header.prev_hash.to_hex(),
                    "time": b.header.timestamp_unix,
                    "difficulty": b.header.difficulty,
                    "reward": b.header.reward_darks,
                    "utxo_root": b.header.utxo_root.to_hex(),
                    "inputs": b.body.inputs.len(),
                    "outputs": b.body.outputs.len(),
                    "kernels": b.body.kernels.len(),
                }));
            }
            // A pruned node has thrown the bodies away but kept every header.
            // Serve those rather than an empty list, with the counts left out
            // so nobody mistakes "not stored" for "zero".
            if out.is_empty() && !g.chain.headers.is_empty() {
                for h in g
                    .chain
                    .headers
                    .iter()
                    .filter(|h| h.height >= from)
                    .take(limit)
                {
                    out.push(json!({
                        "height": h.height,
                        "hash": h.hash.to_hex(),
                        "prev_hash": h.prev_hash.to_hex(),
                        "time": h.timestamp_unix,
                        "difficulty": h.difficulty,
                    }));
                }
            }
            ok(
                json!({
                    "tip_height": tip,
                    "first_height": g.chain.first_height,
                    "pruned": g.chain.is_pruned(),
                    "headers": out,
                }),
                id,
            )
        }

        "mine_one" => {
            // Build the template and mine it without holding the lock.
            let (template, miner_present) = {
                let mut g = state.lock().unwrap();
                match g.miner {
                    None => (None, false),
                    Some(m) => {
                        let txs = g
                            .mempool
                            .select_for_block(nightfall_consensus::MAX_TXS_PER_BLOCK - 1);
                        let built = g.chain.build_template_filtering(&m, txs, now_unix()).ok();
                        // Same as the background miner: what can never go into
                        // a block leaves the pool, instead of being offered to
                        // every template again.
                        let template = built.map(|(t, dropped)| {
                            if !dropped.is_empty() {
                                g.mempool.drop_ids(&dropped);
                            }
                            t
                        });
                        (template, true)
                    }
                }
            };
            if !miner_present {
                return err("mining not enabled on this node", id);
            }
            let Some(template) = template else {
                return err("could not build a block template", id);
            };

            let difficulty = template.header.difficulty;
            let pow_params = {
                let g = state.lock().unwrap();
                g.chain.pow_params()
            };
            let Some((nonce, _)) = nightfall_crypto::mine_interruptible(
                &template.header.pow_preimage(),
                difficulty,
                rand::random(),
                pow_params,
                &|| false,
            ) else {
                return err("mining aborted", id);
            };
            let block = template.seal(nonce);

            let mut g = state.lock().unwrap();
            match g.chain.apply_block(block.clone(), now_unix()) {
                Ok(()) => {
                    g.mempool.remove_included(&block);
                    let _ = g.persist();
                    let response = json!({
                        "height": block.header.height.0,
                        "hash": block.hash().to_hex(),
                        "difficulty": difficulty,
                        "reward": Amount(block.header.reward_darks).to_string(),
                    });
                    g.announce_block(block);
                    ok(response, id)
                }
                Err(e) => err(e.to_string(), id),
            }
        }

        "banner" => ok(
            json!({
                "coin": "NIGHTFALLCOIN",
                "tagline": "Money that refuses to snitch.",
                "max_supply": format!("{MAX_SUPPLY_NIGHT} {TICKER}"),
                "protocol": nightfall_types::PROTOCOL_VERSION,
            }),
            id,
        ),

        other => err(format!("unknown method {other}"), id),
    }
}

/// One page of the light-client feed. Shared by `scan_feed` and the
/// long-lived `scan_subscribe` stream so a phone and a one-shot CLI see
/// the same shape.
/// Most outputs one `scan_feed` page carries, and roughly most bytes. A page
/// always ends on a block boundary and always holds at least one block, so
/// `scanned_to` stays a resumable cursor; a client simply asks again.
///
/// Until 1.1.9 a page was bounded only by its block count (up to 1,024), was
/// built entirely under the node lock, and cloned every body — range proofs
/// included — on the way (NF-2026-004).
const MAX_SCAN_OUTPUTS: usize = 4_096;
const MAX_SCAN_BYTES: usize = 1 << 20;

struct ScanOutput {
    height: u64,
    timestamp: u64,
    commit: [u8; 32],
    ephemeral_pk: [u8; 32],
    output_pk: [u8; 32],
    view_tag: u8,
    payload: Vec<u8>,
    coinbase: bool,
}

fn scan_feed_snapshot(state: &SharedState, from: u64, limit: usize) -> serde_json::Value {
    // Under the lock: copy only the scan fields, within budget.
    let mut outputs: Vec<ScanOutput> = Vec::new();
    let mut spent: Vec<[u8; 32]> = Vec::new();
    let mut scanned_to = from;
    let mut blocks = 0usize;
    let (tip_height, genesis, pruned, available_from) = {
        let g = state.lock().unwrap();
        let chain = &g.chain;
        if from >= chain.first_height {
            let skip = (from - chain.first_height) as usize;
            let mut bytes = 0usize;
            for block in chain.blocks.iter().skip(skip).take(limit) {
                let n = block.body.outputs.len();
                let size: usize = block
                    .body
                    .outputs
                    .iter()
                    .map(|o| 260 + 2 * o.payload.len())
                    .sum::<usize>()
                    + 70 * block.body.inputs.len();
                if blocks > 0
                    && (outputs.len() + n > MAX_SCAN_OUTPUTS || bytes + size > MAX_SCAN_BYTES)
                {
                    break;
                }
                bytes += size;
                blocks += 1;
                scanned_to = scanned_to.max(block.header.height.0);
                spent.extend(block.body.inputs.iter().map(|i| i.commit.0));
                outputs.extend(block.body.outputs.iter().map(|out| ScanOutput {
                    height: block.header.height.0,
                    timestamp: block.header.timestamp_unix,
                    commit: out.commit.0,
                    ephemeral_pk: out.ephemeral_pk,
                    output_pk: out.output_pk,
                    view_tag: out.view_tag,
                    payload: out.payload.clone(),
                    coinbase: out.features.is_coinbase(),
                }));
            }
        }
        (
            chain.tip_height().map(|h| h.0),
            chain.genesis_hash.to_hex(),
            chain.is_pruned(),
            chain.first_height,
        )
    };

    // Outside the lock: the JSON.
    let outputs: Vec<serde_json::Value> = outputs
        .into_iter()
        .map(|o| {
            json!({
                "height": o.height,
                "timestamp": o.timestamp,
                "commit": hex::encode(o.commit),
                "ephemeral_pk": hex::encode(o.ephemeral_pk),
                "output_pk": hex::encode(o.output_pk),
                "view_tag": o.view_tag,
                "payload": hex::encode(&o.payload),
                "coinbase": o.coinbase,
            })
        })
        .collect();
    let spent: Vec<String> = spent.into_iter().map(hex::encode).collect();

    json!({
        "from": from,
        "scanned_to": scanned_to,
        "blocks": blocks,
        "tip_height": tip_height,
        "genesis": genesis,
        "outputs": outputs,
        "spent": spent,
        "heartbeat": false,
        "pruned": pruned,
        "available_from": available_from,
    })
}

/// Push a `scan_feed` page every time the tip moves. The client keeps the
/// TCP connection open; a disconnect is how it unsubscribes.
///
/// A 30-second idle tick sends an empty page (`heartbeat: true`) so a
/// phone can tell a silent node from a dead one without polling.
fn handle_scan_subscribe(
    req: &RpcReq,
    state: &SharedState,
    writer: &mut TcpStream,
    shutdown: &Shutdown,
) -> anyhow::Result<()> {
    let mut from = req.params.get("from").and_then(|v| v.as_u64()).unwrap_or(0);
    let limit = req
        .params
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(256)
        .clamp(1, 1_024) as usize;
    let id = req.id.clone();
    // Subscription slots and write timeouts bound resource use. Keep the
    // stream open because nightfall-wallet follow does not reconnect.
    loop {
        if shutdown.is_requested() {
            break;
        }
        let snap = scan_feed_snapshot(state, from, limit);
        let scanned_to = snap
            .get("scanned_to")
            .and_then(|v| v.as_u64())
            .unwrap_or(from);
        let blocks = snap.get("blocks").and_then(|v| v.as_u64()).unwrap_or(0);
        let res = ok(snap, id.clone());
        writeln!(writer, "{}", serde_json::to_string(&res)?)?;
        writer.flush()?;

        if blocks > 0 && scanned_to >= from {
            from = scanned_to.saturating_add(1);
        }

        let notify = {
            let g = state.lock().unwrap();
            Arc::clone(&g.tip_notify)
        };
        let (lock, cv) = &*notify;
        let seen = lock.lock().map(|g| *g).unwrap_or(0);
        let Ok(guard) = lock.lock() else {
            break;
        };
        if *guard == seen {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let mut g = guard;
            let mut heartbeat_due = false;
            loop {
                if shutdown.is_requested() || *g != seen {
                    break;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    heartbeat_due = true;
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                let waited = cv
                    .wait_timeout(g, remaining.min(Duration::from_millis(250)))
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                g = waited.0;
            }
            if shutdown.is_requested() {
                break;
            }
            if heartbeat_due {
                drop(g);
                let heartbeat = ok(
                    json!({
                        "from": from,
                        "scanned_to": from,
                        "blocks": 0,
                        "tip_height": state.lock().ok().and_then(|st| st.chain.tip_height().map(|h| h.0)),
                        "genesis": state.lock().ok().map(|st| st.chain.genesis_hash.to_hex()),
                        "outputs": [],
                        "spent": [],
                        "heartbeat": true,
                    }),
                    id.clone(),
                );
                writeln!(writer, "{}", serde_json::to_string(&heartbeat)?)?;
                writer.flush()?;
                continue;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_detection() {
        assert!(is_loopback_addr("127.0.0.1:17881"));
        assert!(is_loopback_addr("[::1]:17881"));
        assert!(!is_loopback_addr("0.0.0.0:17881"));
        assert!(!is_loopback_addr("192.168.1.5:17881"));
        assert!(!is_loopback_addr("nonsense"));
    }
    #[test]
    fn resource_slots_are_atomic_and_reclaimed() {
        let active = Arc::new(AtomicUsize::new(0));
        let a = reserve(&active, 2).expect("slot a");
        let b = reserve(&active, 2).expect("slot b");
        assert!(reserve(&active, 2).is_none());
        assert_eq!(active.load(Ordering::Acquire), 2);
        drop(a);
        let c = reserve(&active, 2).expect("reclaimed slot");
        drop(b);
        drop(c);
        assert_eq!(active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn framed_rpc_preserves_pipelining_and_rejects_truncated_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap();
        let sender = thread::spawn(move || {
            let mut stream = TcpStream::connect(port).unwrap();
            stream.write_all(b"{\"id\":1}\n{\"id\":2}\n").unwrap();
        });
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        assert_eq!(
            read_rpc_frame(&mut reader).unwrap(),
            Some(b"{\"id\":1}\n".to_vec())
        );
        assert_eq!(
            read_rpc_frame(&mut reader).unwrap(),
            Some(b"{\"id\":2}\n".to_vec())
        );
        assert_eq!(read_rpc_frame(&mut reader).unwrap(), None);
        sender.join().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap();
        let sender = thread::spawn(move || {
            let mut stream = TcpStream::connect(port).unwrap();
            stream.write_all(b"{\"id\":3}").unwrap();
        });
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        assert_eq!(
            read_rpc_frame(&mut reader).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        sender.join().unwrap();
    }

    #[test]
    fn overlong_frames_fail_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap();
        let sender = thread::spawn(move || {
            let mut stream = TcpStream::connect(port).unwrap();
            let chunk = vec![b'x'; 8_192];
            let mut remaining = MAX_MESSAGE_BYTES + 1;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                if stream.write_all(&chunk[..n]).is_err() {
                    break; // the server correctly closed the overlong connection
                }
                remaining -= n;
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        assert_eq!(
            read_rpc_frame(&mut reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        sender.join().unwrap();
    }

    #[test]
    fn drip_fed_partial_frames_exhaust_absolute_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap();
        let sender = thread::spawn(move || {
            let mut stream = TcpStream::connect(port).unwrap();
            for _ in 0..9 {
                if stream.write_all(b"x").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(60));
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let start = Instant::now();
        assert_eq!(
            read_rpc_frame_with_budget(&mut reader, Duration::from_millis(260))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(3));
        sender.join().unwrap();
    }
    #[test]
    fn idle_wait_does_not_consume_the_frame_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (start, ready) = std::sync::mpsc::channel();

        let sender = thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            ready.recv().unwrap();
            thread::sleep(Duration::from_millis(240));
            s.write_all(b"{\"id\":4}\n").unwrap();
        });

        let (stream, _) = listener.accept().unwrap();
        start.send(()).unwrap();
        let mut reader = BufReader::new(stream);

        assert_eq!(
            read_rpc_frame_with_limits(
                &mut reader,
                Duration::from_millis(80),
                Duration::from_secs(2),
            )
            .unwrap(),
            Some(b"{\"id\":4}\n".to_vec()),
        );
        sender.join().unwrap();
    }

    #[test]
    fn completely_idle_connections_expire() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (start, ready) = std::sync::mpsc::channel();

        let sender = thread::spawn(move || {
            let _s = TcpStream::connect(addr).unwrap();
            ready.recv().unwrap();
            thread::sleep(Duration::from_millis(400));
        });

        let (stream, _) = listener.accept().unwrap();
        start.send(()).unwrap();
        let mut reader = BufReader::new(stream);

        assert_eq!(
            read_rpc_frame_with_limits(
                &mut reader,
                Duration::from_millis(40),
                Duration::from_millis(120),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut,
        );
        sender.join().unwrap();
    }
}

#[cfg(test)]
mod rpc_token_tests {
    use super::*;

    const GOOD: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn loopback_needs_no_token_but_honours_one() {
        assert_eq!(rpc_token_policy("127.0.0.1:17881", false, None), Ok(None));
        assert_eq!(
            rpc_token_policy("127.0.0.1:17881", false, Some(GOOD.into())),
            Ok(Some(GOOD.into()))
        );
    }

    #[test]
    fn a_public_rpc_needs_the_switch_and_a_long_token() {
        assert!(rpc_token_policy("0.0.0.0:17881", false, Some(GOOD.into())).is_err());
        assert!(rpc_token_policy("0.0.0.0:17881", true, None).is_err());
        assert!(rpc_token_policy("0.0.0.0:17881", true, Some("short".into())).is_err());
        assert_eq!(
            rpc_token_policy("0.0.0.0:17881", true, Some(GOOD.into())),
            Ok(Some(GOOD.into()))
        );
    }

    #[test]
    fn tokens_compare_exactly() {
        assert!(token_matches(GOOD, Some(GOOD)));
        assert!(!token_matches(GOOD, None));
        assert!(!token_matches(
            GOOD,
            Some("0123456789abcdef0123456789abcdeX")
        ));
        assert!(!token_matches(GOOD, Some("0123456789abcdef")));
    }
}
