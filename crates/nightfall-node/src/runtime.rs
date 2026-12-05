//! Node state, P2P server, and the mining loop.

use crate::rpc;
use crate::session::{
    fanout_block, fluff_tx, inbound_key, outbound_key, stem_tx, SessionHandle, SessionPool,
};
use nightfall_consensus::{
    precheck_pow, Block, BlockTemplate, Chain, Mempool, PowVerdict, PRUNE_KEEP_BLOCKS,
};
use nightfall_crypto::{default_threads, mine_parallel, Address};
use nightfall_ledger::Transaction;
use nightfall_p2p::{
    broadcast_block, connect_peer_via, dialable_addr, handshake, is_directory_addr,
    looks_like_dial_target, read_msg, write_msg, PeerMsg, SocksProxy, DEFAULT_TOR_PROXY,
    MAX_BLOCKS_PER_REQUEST, MAX_PEERS_PER_MSG,
};
use nightfall_storage::{now_unix, ChainStore};
use nightfall_types::NetworkId;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::BufReader;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub type SharedState = Arc<Mutex<NodeInner>>;

#[derive(Default)]
pub(crate) struct Workers {
    handles: Mutex<Vec<JoinHandle<()>>>,
    accepting: AtomicBool,
}

impl Workers {
    pub(crate) fn new() -> Self {
        Self {
            handles: Mutex::new(Vec::new()),
            accepting: AtomicBool::new(true),
        }
    }

    /// Retire completed handles before adding more.
    /// Joining happens outside the registry lock.
    fn reap_finished(&self) -> usize {
        let mut finished = Vec::new();

        {
            let mut handles = self.handles.lock().unwrap();
            let mut i = 0;

            while i < handles.len() {
                if handles[i].is_finished() {
                    finished.push(handles.swap_remove(i));
                } else {
                    i += 1;
                }
            }
        }

        let n = finished.len();

        for handle in finished {
            let _ = handle.join();
        }

        n
    }

    pub(crate) fn spawn<F>(&self, work: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.reap_finished();

        let mut handles = self.handles.lock().unwrap();

        if !self.accepting.load(Ordering::Acquire) {
            return;
        }

        handles.push(thread::spawn(work));
    }

    fn stop_accepting(&self) {
        let _handles = self.handles.lock().unwrap();
        self.accepting.store(false, Ordering::Release);
    }

    /// Wait for every worker only up to a global deadline. Report unfinished
    /// workers instead of hanging indefinitely. Workers are never joined
    /// while the registry mutex is held.
    fn join_all_bounded(&self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let (finished, outstanding) = {
                let mut handles = self.handles.lock().unwrap();
                let mut finished = Vec::new();
                let mut i = 0;
                while i < handles.len() {
                    if handles[i].is_finished() {
                        finished.push(handles.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
                (finished, handles.len())
            };

            for handle in finished {
                handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("node worker panicked during shutdown"))?;
            }
            if outstanding == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                tracing::error!(outstanding, "node shutdown deadline exceeded");
                anyhow::bail!("node shutdown timed out with {outstanding} workers running");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

#[derive(Default)]
pub(crate) struct Shutdown {
    requested: AtomicBool,
    wake: Condvar,
    lock: Mutex<()>,
    next_socket_id: AtomicU64,
    pending_sockets: Mutex<HashMap<u64, TcpStream>>,
}

pub(crate) struct PendingSocket {
    shutdown: Arc<Shutdown>,
    id: u64,
}

impl Drop for PendingSocket {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.shutdown.pending_sockets.lock() {
            pending.remove(&self.id);
        }
    }
}

impl Shutdown {
    fn request(&self) {
        self.requested.store(true, Ordering::Release);
        self.wake.notify_all();

        let sockets = self
            .pending_sockets
            .lock()
            .map(|mut pending| {
                pending
                    .drain()
                    .map(|(_, stream)| stream)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        for stream in sockets {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    pub(crate) fn track_socket(
        self: &Arc<Self>,
        stream: &TcpStream,
    ) -> std::io::Result<PendingSocket> {
        if self.is_requested() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "node shutdown requested",
            ));
        }

        let tracked = stream.try_clone()?;
        let id = self.next_socket_id.fetch_add(1, Ordering::Relaxed);

        let mut pending = self
            .pending_sockets
            .lock()
            .map_err(|_| std::io::Error::other("pending socket registry lock poisoned"))?;

        if self.is_requested() {
            drop(pending);
            let _ = tracked.shutdown(std::net::Shutdown::Both);
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "node shutdown requested",
            ));
        }

        pending.insert(id, tracked);

        Ok(PendingSocket {
            shutdown: Arc::clone(self),
            id,
        })
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    pub(crate) fn wait_timeout(&self, duration: Duration) -> bool {
        if self.is_requested() {
            return true;
        }

        let Ok(guard) = self.lock.lock() else {
            return self.is_requested();
        };

        if self.is_requested() {
            return true;
        }

        let _ = self.wake.wait_timeout(guard, duration);
        self.is_requested()
    }
}

/// Soft cap on live sessions. A seed that sits at this number and then
/// refuses Hello is how new wallets freeze on genesis: they never learn
/// another address. 128 still fits a 1 GiB VPS; overflow is handled by
/// evicting a caught-up inbound, not by dropping the newcomer.
const MAX_PEERS: usize = 128;
/// Extra inbound Hellos accepted while at `MAX_PEERS` so a genesis node
/// can introduce itself. After Hello we evict a synced session. Without
/// this burst the next TCP is discarded before we know they need the chain.
const IBD_ACCEPT_BURST: usize = 32;
/// A peer this many blocks from our tip is treated as caught up and can
/// give up its seat for someone who is not.
pub const IBD_BEHIND: u64 = 8;
/// How often live sessions are asked for their tip. Push is the main path;
/// this is the safety net for a missed `InvBlock`.
const STATUS_TICK: Duration = Duration::from_secs(4);

pub struct NodeConfig {
    pub network: NetworkId,
    pub datadir: PathBuf,
    pub p2p_listen: String,
    pub rpc_listen: String,
    pub connect: Vec<String>,
    pub mine: bool,
    pub miner: Option<Address>,
    /// SOCKS5 proxy for outbound P2P (`127.0.0.1:9050` for Tor).
    pub proxy: Option<String>,
    /// Public light-client HTTP API. Empty / None = off.
    pub mobile_listen: Option<String>,
    /// HTTPS directory of listening nodes. `None` uses the compiled mainnet
    /// default. `Some("off")` disables the fetch.
    pub peers_url: Option<String>,
    /// Answer the handshake, hand over the address book, hang up.
    ///
    /// A seed does two unrelated jobs, and only one of them needs a socket
    /// held open. Relaying blocks needs a live session. *Introducing* — the
    /// job a fresh install actually needs — is one round trip: hello, here is
    /// who else answers, goodbye.
    ///
    /// Keeping those introductions as live sessions is what caps a seed at
    /// `MAX_PEERS`. Two seeds at 128 seats are 256 concurrent slots for the
    /// whole network; a thousand new installs in the same minute simply fail
    /// to find anyone. Hanging up turns the same machine from 128 seats into
    /// thousands of introductions per second, because nothing is retained.
    ///
    /// The node still syncs and still dials out — it just refuses to be
    /// anybody's long-term peer.
    pub introducer: bool,
    /// Drop block bodies older than the reorg window. UTXO and headers stay.
    /// Seeds that serve IBD or the light API must leave this off.
    pub prune: bool,
}

/// Where a new install finds listening nodes when the compiled-in seeds
/// are full or filtered. Served by the website Worker over 443.
pub const DEFAULT_PEERS_DIRECTORY: &str = "https://nightfallcoin.org/peers";
/// After an inbound peer is at our tip, wait this long (they get a peer
/// list and a last page of blocks) and then hang up. The seed is a
/// doorbell, not a living room.
pub const INTRO_GRACE_SECS: u64 = 30;

pub struct NodeInner {
    pub chain: Chain,
    pub mempool: Mempool,
    pub store: ChainStore,
    pub network: NetworkId,
    /// Addresses we can dial back (peers' advertised listen addresses).
    pub peer_addrs: HashSet<String>,
    pub miner: Option<Address>,
    pub bootstrap: Vec<String>,
    /// Port we accept connections on, advertised in every handshake.
    pub listen_port: u16,
    /// Hand over the address book and hang up. See `NodeConfig::introducer`.
    pub introducer: bool,
    /// Peers that told us in the handshake they still hold the whole chain.
    ///
    /// Pruning is a fine thing for a laptop and a bad thing for everyone if
    /// nobody notices who did it. A pruned peer relays new blocks perfectly
    /// and answers `GetBlocks` below its horizon with nothing — which the
    /// sync loop reads as "the chain ends here" and stops. A node whose peer
    /// list happened to be all pruned could therefore never finish catching
    /// up, and nothing in any log would say why.
    ///
    /// So the handshake says it, and initial block download asks these first.
    pub archive_peers: HashSet<String>,
    pub mining_enabled: Arc<AtomicBool>,
    /// Bumped whenever the tip changes. The miner watches this to abandon a
    /// stale template instantly.
    pub tip_epoch: Arc<AtomicU64>,
    /// Total hashes computed by this node's miner. The UI samples it to show a
    /// real hashrate instead of a guess.
    pub hashes_total: Arc<AtomicU64>,
    /// Blocks this node mined itself.
    pub blocks_found: Arc<AtomicU64>,
    /// Unix time the node started, for uptime display.
    pub started_at: u64,
    /// Blocks that did not extend our tip but whose parent we hold, keyed by
    /// the parent's hash so a branch can be walked forward and weighed.
    ///
    /// Bounded, and cleared whenever the tip moves — this is a scratch pad for
    /// resolving a fork in progress, not a second chain store.
    pub branch: HashMap<[u8; 32], Block>,
    /// Highest tip height any peer has told us about.
    ///
    /// Learned from handshakes, in both directions. Used to hold mining back
    /// while we are behind, so nobody spends hashes extending a tip the network
    /// has already left. Decays back to our own height when peers vanish, so a
    /// node whose peers went away can still mine rather than stalling forever.
    pub best_peer_height: u64,
    /// When `best_peer_height` was last confirmed by a peer.
    pub best_peer_seen: u64,
    /// When we last made progress towards a peer's reported height.
    ///
    /// Reset whenever our tip moves. If it stops moving while a peer still
    /// claims to be ahead, the gap is a fork rather than lag, and mining
    /// resumes rather than waiting on something unreachable.
    pub behind_since: u64,
    /// Software version each peer announced, by address.
    ///
    /// The handshake has always carried an agent string and the node has always
    /// thrown it away, which meant the one question worth asking during an
    /// incident — *what is everyone else running?* — had no answer anywhere.
    /// A network of a dozen nodes where a known-bad release is still mining is
    /// a very different situation from one where everybody upgraded, and until
    /// now the two were indistinguishable from the inside.
    pub peer_agents: HashMap<String, String>,
    /// When each entry of `peer_agents` was last seen.
    ///
    /// Without it the census only ever grew: an entry was written at the
    /// handshake and never removed, so `peer_versions` was everyone met since
    /// the node started, long-gone 0.8 nodes included. Entries now expire
    /// [`PEER_AGENT_TTL_SECS`] after the peer was last connected, and a peer
    /// with a live session never expires.
    peer_agent_seen: HashMap<String, u64>,
    /// Last advertised tip height per live session key (`in:…` / `out:…`).
    session_height: HashMap<String, u64>,
    /// Listen addresses that answered a handshake we started, with when.
    /// Those are the only IPs we publish: we know they answer. An address
    /// not confirmed again within [`REACHABLE_TTL_SECS`] is no longer passed
    /// on, so the directory does not keep pointing new nodes at machines
    /// that went away.
    reachable_listen: HashMap<String, u64>,
    /// When we last tried to dial back a peer that connected to us.
    probed_listen: HashMap<String, u64>,
    /// What the optional UPnP port mapping achieved, for the status screen.
    upnp_status: Option<String>,
    /// Replay from disk is still running. P2P waits; RPC/light already answer.
    pub(crate) loading: bool,
    pub(crate) preview_blocks: u64,
    /// Blocks the loader expects in total, from the stored block count.
    /// Zero when unknown — a progress bar with no denominator is worse
    /// than a plain counter, so the UI falls back rather than guessing.
    pub(crate) preview_total: u64,
    pub(crate) preview_tip: String,
    pub(crate) last_dial_error: Option<String>,
    /// Next height a catch-up page should request, so two peers do not
    /// fetch the same 128-block slice.
    ibd_from: u64,
    ibd_buffer: BTreeMap<u64, IbdBatch>,
    /// Set while a reorg candidate is being rebuilt and verified.
    ///
    /// Rebuilding is measured in tens of seconds on a chain of any size, and
    /// every peer thread that fails to connect a block reaches the same
    /// conclusion at the same moment. Without this they all start, and because
    /// each one finishes by taking the state lock to swap chains, the node
    /// spends minutes doing the same arithmetic n times to arrive at the answer
    /// the first one already had. One at a time; the rest skip the round.
    pub reorg_in_flight: Arc<AtomicBool>,
    /// Unix time of the last side-channel reorg fetch. A peer that is
    /// ahead on a *fork* cannot be caught by `GetBlocks` — those blocks
    /// do not connect to our tip — so we pull their chain on a fresh
    /// socket. Without a throttle, every 4-second Status tick would
    /// start the same download.
    pub last_reorg_fetch: HashMap<String, u64>,
    /// Whether the relay floor applied to the next block at the last tip
    /// change; see `sweep_mempool_for_relay_floor`.
    relay_floor_active: bool,
    /// Peers whose heavier branch failed validation, and until when we do
    /// not download it again. Separate from `last_reorg_fetch` on purpose:
    /// that map is capped, and peers on old rules after a network upgrade
    /// must not fill it and lock out a peer with a valid heavier branch.
    pub invalid_branch_until: HashMap<String, u64>,
    /// Last time a 1-second ticker stored the wall clock. A jump larger than
    /// [`SLEEP_GAP_SECS`] means the process was frozen (lid closed). Mining
    /// must not resume on the stale tip.
    pub last_wall_tick: AtomicU64,
    /// Sockets that are open right now. Announce writes here. A wallet behind
    /// NAT stays in real time because its outbound to a seed lives in this
    /// pool, not because anyone can dial it back.
    pub sessions: Arc<SessionPool>,
    /// Registry for every node-owned background thread. Relay sends use the
    /// same registry so shutdown can wait until no node worker remains.
    pub(crate) workers: Arc<Workers>,
    /// Generation counter + condvar. Bumped with the tip so a wallet scan
    /// thread can sleep until there is something new to look at, instead of
    /// polling the whole chain every few seconds.
    pub tip_notify: Arc<(Mutex<u64>, Condvar)>,
    /// Outbound dials go through this when set. Inbound listen is unchanged.
    pub proxy: Option<SocksProxy>,
    /// Last successful outbound went through the SOCKS proxy.
    pub last_tor_ok: Arc<AtomicBool>,
    /// Transactions in the Dandelion stem phase, waiting to fluff.
    ///
    /// Keyed by txid. The embargo is a few tens of seconds so a stem that
    /// dies mid-path still reaches the network.
    pub stem_embargo: HashMap<String, u64>,
    /// Addresses that completed a handshake this process. Gossip from
    /// `GetPeers` is not enough — that is how a `peers.json` filled with
    /// Tor exits and produced 51 hung SYN_SENT while the seed sat one
    /// socket away.
    pub confirmed_peers: HashSet<String>,
    /// Peers explicitly disabled for this process lifetime.
    ///
    /// Supervisors, handshakes, gossip, and directory discovery must not
    /// silently re-enable one. `add_peer` is the explicit re-enable path.
    suppressed_peers: HashSet<String>,
    /// Advertised dial address belonging to each live inbound session.
    ///
    /// Inbound session keys contain the observed ephemeral source port,
    /// so this mapping is required to disconnect a logically removed peer.
    inbound_peer_addrs: HashMap<String, String>,
    /// Set when a peer is ahead and their blocks do not connect to our tip.
    /// Mining on that tip deepens a fork; this does not expire with the
    /// catch-up window.
    pub stalled_on_fork: AtomicBool,
    /// How many of our blocks the last reorg probe would rewind. 0 if unknown.
    /// Past [`nightfall_consensus::MAX_REORG_DEPTH`] the node cannot adopt
    /// the heavier chain; the UI must say so instead of "1 block behind".
    pub fork_rewind: AtomicU64,
    /// Worker count for the miner. Read each template so a GUI slider lands
    /// without restarting the process. Capped at 64 (32 MiB each).
    pub mining_threads: Arc<AtomicUsize>,
    pub hashrate_prev_total: AtomicU64,
    /// Hashes in the last one-second heartbeat. Integer H/s for RPC.
    pub hashrate_hps: AtomicU64,
    /// Why the miner is producing nothing while it is switched on.
    ///
    /// 0 = hashing, 1 = holding off because a peer is ahead, 2 = the chain
    /// will not give us a template. Before 0.8.4 all three looked identical
    /// from outside: "mining: on, hashrate: 0", and the only way to tell them
    /// apart was to read a log at the right second.
    pub mining_idle_reason: AtomicU8,
    /// `Some(n)` = keep only `n` full bodies. `None` = archive.
    pub prune_keep: Option<usize>,
}

/// Upper bound on buffered branch blocks. A fork deeper than this is past
/// MAX_REORG_DEPTH territory anyway, and an unbounded map is somewhere a peer
/// could put arbitrary data.
const MAX_BRANCH_BLOCKS: usize = 600;

/// Where known peer addresses are kept between runs.
fn peers_file(datadir: &std::path::Path) -> PathBuf {
    datadir.join("peers.json")
}

/// Addresses to dial on the next start.
///
/// Without this, a peer added by hand lives only as long as the process. The
/// wallet tells someone with no peers to add one; they do; they quit; and the
/// next launch is back to knowing nobody — mining alone again, which is the
/// failure this whole network has already paid for twice. Anything learned or
/// entered is worth keeping.
fn load_known_peers(datadir: &std::path::Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(peers_file(datadir)) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<String>>(&raw)
        .unwrap_or_default()
        .into_iter()
        // Re-validate on the way in: the file is editable, and an address that
        // does not parse should be dropped rather than dialled.
        .filter(|a| a.parse::<std::net::SocketAddr>().is_ok() || a.contains(':'))
        .take(MAX_PEERS)
        .collect()
}

impl NodeInner {
    /// Read under the caller's existing state lock; wallet decisions must not
    /// compare their scan against the partial chain of an active disk replay.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// For absence-based wallet decisions while the caller holds the state lock.
    pub fn wallet_chain_settled(&self) -> bool {
        if self.loading
            || self.reorg_in_flight.load(Ordering::SeqCst)
            || self.stalled_on_fork.load(Ordering::SeqCst)
            || catchup_behind(self).unwrap_or(0) > 0
        {
            return false;
        }
        if !self.sessions.is_empty() {
            self.best_peer_height > 0
                && self.chain.tip_height().map(|h| h.0).unwrap_or(0) >= self.best_peer_height
        } else {
            self.network == NetworkId::Devnet && self.best_peer_height == 0
        }
    }

    pub fn persist(&mut self) -> anyhow::Result<()> {
        if let Some(keep) = self.prune_keep {
            match self.chain.prune_keep(keep) {
                Ok(0) => {}
                Ok(n) => tracing::info!("pruned {n} old block bodies (keeping {keep})"),
                Err(e) => tracing::warn!("prune failed: {e}"),
            }
        }
        self.store.save(&self.chain)
    }

    /// Write known peers out, so the next start is not back to zero.
    pub fn persist_peers(&self, datadir: &std::path::Path) {
        let seeds = self
            .network
            .seed_nodes()
            .iter()
            .map(|s| s.to_string())
            .chain(self.bootstrap.iter().cloned());
        let mut all = peers_to_remember(seeds, self.confirmed_peers.iter().cloned());
        all.sort();
        if let Ok(json) = serde_json::to_string_pretty(&all) {
            let path = peers_file(datadir);
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
    }

    fn bump_tip(&mut self) {
        self.sweep_mempool_for_relay_floor();
        self.tip_epoch.fetch_add(1, Ordering::SeqCst);
        self.stalled_on_fork.store(false, Ordering::SeqCst);
        self.fork_rewind.store(0, Ordering::SeqCst);
        // Our chain moved, so whatever gap remains is being closed. Anything
        // that stops moving while a peer claims more is a fork, and the mining
        // hold-off gives up on it — see MAX_CATCHUP_WAIT_SECS.
        self.behind_since = now_unix();
        if let Ok(mut gen) = self.tip_notify.0.lock() {
            *gen = gen.wrapping_add(1);
        }
        self.tip_notify.1.notify_all();
    }

    /// When the next block is the first under the relay floor, entries the
    /// floor refuses leave the pool: they were accepted under the old policy
    /// and would otherwise be relayed and mined as if accepted under the new
    /// one (audit U04). Only on the transition, and only the fee check.
    fn sweep_mempool_for_relay_floor(&mut self) {
        let active = self.chain.ledger.hardening_active(self.chain.next_height());
        if active && !self.relay_floor_active {
            let chain = &self.chain;
            let dropped = self
                .mempool
                .unacceptable_ids(|tx| chain.relay_fee_ok(tx).is_ok());
            if !dropped.is_empty() {
                let n = self.mempool.drop_ids(&dropped);
                tracing::info!("relay floor active: dropped {n} mempool tx(s) below it");
            }
        }
        self.relay_floor_active = active;
    }

    pub fn submit_tx(&mut self, tx: Transaction) -> Result<String, String> {
        self.chain.relay_fee_ok(&tx)?;
        self.chain.precheck_tx(&tx).map_err(|e| e.to_string())?;
        self.submit_checked_tx(tx)
    }

    /// The rest of [`submit_tx`](Self::submit_tx) for a transaction whose
    /// admission checks already passed.
    fn submit_checked_tx(&mut self, tx: Transaction) -> Result<String, String> {
        let id = tx.txid().to_hex();
        match self.mempool.insert_checked(tx.clone(), now_unix()) {
            nightfall_consensus::InsertOutcome::Added => {}
            nightfall_consensus::InsertOutcome::Known => return Ok(id),
            nightfall_consensus::InsertOutcome::Conflict => {
                return Err("another pending transaction already spends one of these inputs".into())
            }
            // Never report a payment as accepted that was neither stored nor
            // relayed: the wallet would show it pending forever.
            nightfall_consensus::InsertOutcome::Full => {
                return Err("this node's mempool is full; try again shortly".into())
            }
        }
        // Origin always stems: the first hop is one random peer, not a
        // broadcast that paints this node as the sender.
        propagate_from_inner(self, &tx, None, true);
        Ok(id)
    }

    /// Addresses a stranger may be told to dial. Seeds plus nodes that
    /// completed an outbound handshake with us and whose address is
    /// globally routable. This is the protocol directory — not "everyone
    /// who ever connected".
    pub fn publishable_peers(&self) -> Vec<String> {
        merge_directory_peers(
            self.network.seed_nodes().iter().map(|s| s.to_string()),
            self.fresh_reachable(now_unix()),
            MAX_PEERS_PER_MSG,
        )
    }

    /// Listen addresses confirmed reachable within [`REACHABLE_TTL_SECS`].
    fn fresh_reachable(&self, now: u64) -> Vec<String> {
        fresh_entries(&self.reachable_listen, now, REACHABLE_TTL_SECS)
    }

    pub(crate) fn set_upnp_status(&mut self, status: Option<String>) {
        self.upnp_status = status;
    }

    /// How many listening nodes this node currently passes on, seeds excluded.
    pub fn reachable_node_count(&self, now: u64) -> usize {
        self.fresh_reachable(now).len()
    }

    /// Record that `addr` answered a handshake we started.
    fn note_reachable(&mut self, addr: &str, now: u64) {
        if !is_directory_addr(addr) {
            return;
        }
        if !self.reachable_listen.contains_key(addr) && self.reachable_listen.len() >= MAX_REACHABLE
        {
            self.reachable_listen
                .retain(|_, at| now.saturating_sub(*at) < REACHABLE_TTL_SECS);
            if self.reachable_listen.len() >= MAX_REACHABLE {
                return;
            }
        }
        self.reachable_listen.insert(addr.to_string(), now);
    }

    /// Versions of the peers connected now or within [`PEER_AGENT_TTL_SECS`].
    /// Expired entries are dropped as a side effect.
    pub fn recent_peer_versions(&mut self, now: u64) -> BTreeMap<String, usize> {
        let live: HashSet<String> = self.inbound_peer_addrs.values().cloned().collect();
        retain_recent_agents(&mut self.peer_agents, &mut self.peer_agent_seen, &live, now)
    }

    /// Whether to dial `addr` back to find out if it accepts connections.
    /// Rate-limited per address, and never for one we already know answers.
    fn claim_probe(&mut self, addr: &str, now: u64) -> bool {
        if !is_directory_addr(addr) || self.suppressed_peers.contains(addr) {
            return false;
        }
        claim_probe_slot(&self.reachable_listen, &mut self.probed_listen, addr, now)
    }

    pub fn dialable_peers(&self) -> Vec<String> {
        // Official seeds always stay in the set. A genesis-mismatch drop
        // removes a learned address; it must not also forget the compiled-in
        // names, because those are the ones that come back on the right chain
        // after an upgrade.
        let all: HashSet<String> = self
            .network
            .seed_nodes()
            .iter()
            .map(|s| s.to_string())
            .chain(self.bootstrap.iter().cloned())
            .chain(self.peer_addrs.iter().cloned())
            .filter(|addr| !self.suppressed_peers.contains(addr))
            .collect();

        // Archives first when we are behind.
        //
        // A pruned peer answers `GetBlocks` below its horizon with nothing,
        // and the sync loop reads an empty batch as the end of the chain and
        // stops. Dialling in arbitrary order therefore means a node catching
        // up can spend its whole round on peers that structurally cannot help
        // it, with no error anywhere. Once we are at the tip the distinction
        // stops mattering — a pruned peer relays new blocks as well as any
        // other — so the ordering only applies while there is catching up to
        // do, and nobody is excluded either way.
        let mut ordered: Vec<String> = Vec::with_capacity(all.len());
        if self.behind_a_peer() {
            let (archive, rest): (Vec<String>, Vec<String>) = all
                .into_iter()
                .partition(|a| self.archive_peers.contains(a) || self.is_compiled_seed(a));
            ordered.extend(archive);
            ordered.extend(rest);
        } else {
            ordered.extend(all);
        }
        ordered.truncate(MAX_PEERS);
        ordered
    }

    /// A compiled-in seed is assumed to be an archive until it says otherwise.
    /// Without this a fresh node, which has spoken to nobody and so knows of
    /// no archives, would sort its only useful contacts last.
    fn is_compiled_seed(&self, addr: &str) -> bool {
        self.network.seed_nodes().contains(&addr)
    }

    /// Is some peer reporting a height above ours?
    fn behind_a_peer(&self) -> bool {
        let ours = self.chain.tip_height().map(|h| h.0).unwrap_or(0);
        self.best_peer_height > ours
    }

    /// Stop dialling an address that can never peer with us.
    ///
    /// After a chain reset the old network is still out there: same ports,
    /// same `peers.json` entries, different genesis. Paying a handshake to
    /// each of them every round is how nodes fell a minute behind a miner
    /// on the same LAN while every log line looked healthy.
    fn forget_incompatible(&mut self, addr: &str) {
        self.peer_addrs.remove(addr);
        self.confirmed_peers.remove(addr);
        self.bootstrap.retain(|a| a != addr);
        self.sessions.remove(addr);
        self.sessions.remove(&outbound_key(addr));
        self.sessions.remove(&inbound_key(addr));
        tracing::info!("dropped {addr}: incompatible genesis");
    }

    fn mark_confirmed(&mut self, addr: String) {
        if self.suppressed_peers.contains(&addr) {
            return;
        }
        self.confirmed_peers.insert(addr.clone());
        self.peer_addrs.insert(addr);
    }

    /// Announce a block on every live socket.
    ///
    /// The old path dialled each listen address from scratch. That is how a
    /// miner behind NAT never heard the next block: nobody could complete the
    /// SYN. Writing the block onto the socket the peer already opened is the
    /// whole difference between "in real time" and "on the next poll".
    pub fn announce_block(&self, block: Block) {
        let live = self.sessions.all();
        if live.is_empty() {
            fallback_dial_block(&self.dialable_peers(), &block, self);
            return;
        }
        let workers = Arc::clone(&self.workers);
        fanout_block(&live, &block, move |work| workers.spawn(work));
    }
}

/// Last-resort dial when we have no live sessions yet (process just started,
/// or every socket dropped at once). Seeds only — learned NAT addresses will
/// not answer.
fn parse_proxy_cfg(raw: Option<&str>) -> anyhow::Result<Option<SocksProxy>> {
    match raw.map(str::trim) {
        None | Some("") => SocksProxy::parse(DEFAULT_TOR_PROXY)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("{e}")),
        Some("off") | Some("none") | Some("clearnet") => Ok(None),
        Some(s) => SocksProxy::parse(s)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("{e}")),
    }
}

fn fallback_dial_block(peers: &[String], block: &Block, inner: &NodeInner) {
    let network = inner.network;
    let genesis = inner.chain.genesis_hash;
    let height = inner.chain.tip_height().map(|h| h.0).unwrap_or(0);
    let tip = inner.chain.tip_hash();
    let port = inner.listen_port;
    let pruned = inner.chain.is_pruned();
    let first_h = inner.chain.first_height;
    for addr in peers.iter().take(4) {
        let block = block.clone();
        let addr = addr.clone();
        let proxy = inner.proxy.clone();
        let workers = Arc::clone(&inner.workers);
        workers.spawn(move || {
            if let Ok((mut s, _tor)) = connect_peer_via(&addr, 3000, proxy.as_ref()) {
                if handshake(&mut s, network, genesis, height, tip, port, pruned, first_h).is_ok() {
                    let _ = broadcast_block(&mut s, &block);
                }
            }
        });
    }
}

fn fallback_stem_tx(peers: &[String], tx: &Transaction, inner: &NodeInner) {
    let Some(addr) = peers.iter().next().cloned() else {
        return;
    };
    let network = inner.network;
    let genesis = inner.chain.genesis_hash;
    let height = inner.chain.tip_height().map(|h| h.0).unwrap_or(0);
    let tip = inner.chain.tip_hash();
    let port = inner.listen_port;
    let pruned = inner.chain.is_pruned();
    let first_h = inner.chain.first_height;
    let proxy = inner.proxy.clone();
    let tx = tx.clone();
    let workers = Arc::clone(&inner.workers);
    workers.spawn(move || {
        if let Ok((mut s, _tor)) = connect_peer_via(&addr, 3000, proxy.as_ref()) {
            if handshake(&mut s, network, genesis, height, tip, port, pruned, first_h).is_ok() {
                let _ = nightfall_p2p::broadcast_tx(&mut s, &tx);
            }
        }
    });
}

/// Probability a relay stays in the stem phase (Dandelion++).
const DANDELION_STEM_P: f64 = 0.90;
const DANDELION_EMBARGO_MIN: u64 = 12;
const DANDELION_EMBARGO_MAX: u64 = 28;

fn embargo_deadline() -> u64 {
    let span = DANDELION_EMBARGO_MAX - DANDELION_EMBARGO_MIN + 1;
    now_unix() + DANDELION_EMBARGO_MIN + (rand::random::<u64>() % span)
}

fn propagate_from_inner(
    inner: &mut NodeInner,
    tx: &Transaction,
    from_key: Option<&str>,
    origin: bool,
) {
    let stem = origin || rand::random::<f64>() < DANDELION_STEM_P;
    let live = inner.sessions.all();
    let workers = Arc::clone(&inner.workers);
    if stem && stem_tx(&live, tx, from_key, |work| workers.spawn(work)) {
        inner
            .stem_embargo
            .insert(tx.txid().to_hex(), embargo_deadline());
        return;
    }
    if live.is_empty() {
        fallback_stem_tx(&inner.dialable_peers(), tx, inner);
        return;
    }
    let workers = Arc::clone(&inner.workers);
    fluff_tx(&live, tx, from_key, move |work| workers.spawn(work));
    inner.stem_embargo.remove(&tx.txid().to_hex());
}

fn propagate_tx(state: &SharedState, tx: &Transaction, from_key: Option<&str>, origin: bool) {
    if let Ok(mut g) = state.lock() {
        propagate_from_inner(&mut g, tx, from_key, origin);
    }
}

fn spawn_dandelion_fluff(state: SharedState, shutdown: Arc<Shutdown>, workers: Arc<Workers>) {
    workers.spawn(move || loop {
        if shutdown.wait_timeout(Duration::from_secs(2)) {
            break;
        }
        let now = now_unix();
        let due: Vec<Transaction> = {
            let Ok(mut g) = state.lock() else {
                continue;
            };
            let ids: Vec<String> = g
                .stem_embargo
                .iter()
                .filter(|(_, t)| **t <= now)
                .map(|(id, _)| id.clone())
                .collect();
            let mut txs = Vec::new();
            for id in ids {
                g.stem_embargo.remove(&id);
                if let Some(tx) = g.mempool.txs.get(&id).cloned() {
                    txs.push(tx);
                }
            }
            txs
        };
        for tx in due {
            if let Ok(g) = state.lock() {
                let workers = Arc::clone(&g.workers);
                fluff_tx(&g.sessions.all(), &tx, None, move |work| {
                    workers.spawn(work)
                });
            }
        }
    });
}

#[derive(Clone)]
pub struct StatusSnap {
    pub blocks: u64,
    /// While `loading`, how many blocks the file is expected to hold.
    /// Zero if the stored count is unknown.
    pub loading_total: u64,
    pub tip: String,
    pub peers: usize,
    pub mempool: usize,
    pub mining: bool,
    pub minted: u64,
    pub burned_fees: u64,
    pub difficulty: u64,
    pub total_work: u128,
    pub utxos: usize,
    pub utxo_root: String,
    pub supply_ok: bool,
    pub hashes_total: u64,
    pub blocks_found: u64,
    pub tip_height: u64,
    pub coinbase_maturity: u64,
    pub kernels: u64,
    pub counts_verified: bool,
    pub started_at: u64,
    /// How far behind the best peer, so the UI can say why mining is paused
    /// instead of appearing to do nothing.
    pub blocks_behind: u64,
    /// Sockets that are actually open, not entries in the address book.
    pub live_peers: usize,
    /// Outbound P2P is going through SOCKS5 (typically Tor).
    pub tor_proxy: bool,
    /// Transaction relay uses Dandelion-class stem/fluff.
    pub dandelion: bool,
    /// Why the last outbound dial failed, if we have no live peers.
    pub last_dial_error: Option<String>,
    /// True while the chain is still being replayed from disk.
    pub loading: bool,
    /// Unix time of the tip block. 0 while loading or on an empty chain.
    pub tip_time: u64,
    /// Handshake agent strings, counted. Empty until a peer completes Hello.
    pub peer_versions: BTreeMap<String, usize>,
    pub stalled_on_fork: bool,
    pub reorg_in_flight: bool,
    pub best_peer_height: u64,
    pub fork_rewind: u64,
    /// Hashes per second over the last heartbeat. 0 when not mining.
    pub hashrate: u64,
    /// Empty while hashing. Otherwise why a switched-on miner is idle, so the
    /// UI can say it instead of showing "mining · 0 H/s" and leaving the user
    /// to guess.
    pub mining_idle: &'static str,
    pub mining_threads: usize,
    pub sync_hold: SyncHold,
    /// True when old block bodies have been discarded.
    pub pruned: bool,
    /// First height whose body is still on disk. 0 = archive.
    pub prune_height: u64,
    /// Listening nodes confirmed reachable in the last 24 hours, seeds
    /// excluded: the ones this node passes on to others.
    pub reachable_nodes: usize,
    /// Outcome of the optional UPnP port mapping; `None` when it is off.
    pub upnp: Option<String>,
}

/// Why mining is held, for the UI. Distinct from the mining-hold number
/// `blocks_behind`, which is forced to 1 on a fork and used to look like lag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncHold {
    Synced,
    CatchingUp(u64),
    CompetingTip { reorging: bool },
    DeadBranch { gap: u64 },
}

/// Pure so the GUI labels can be tested without a node.
pub fn classify_sync_hold(
    stalled_on_fork: bool,
    reorg_in_flight: bool,
    fork_rewind: u64,
    our_height: u64,
    best_peer_height: u64,
    catchup: Option<u64>,
) -> SyncHold {
    if stalled_on_fork || reorg_in_flight {
        // Only the rewind decides. 1.0.5 also counted how far the peer was
        // *ahead*, so a node 4,600 blocks behind on a three-block fork (issue
        // #40) was told it sat on a dead branch "4,600 blocks back" — a number
        // that described its lag, not its fork, and pointed at a resync when
        // the real fault was elsewhere.
        let _ = (our_height, best_peer_height);
        if fork_rewind > nightfall_consensus::MAX_REORG_DEPTH as u64 {
            return SyncHold::DeadBranch { gap: fork_rewind };
        }
        return SyncHold::CompetingTip {
            reorging: reorg_in_flight,
        };
    }
    match catchup {
        Some(n) if n > 0 => SyncHold::CatchingUp(n),
        _ => SyncHold::Synced,
    }
}

pub struct NodeHandle {
    state: SharedState,
    mining_enabled: Arc<AtomicBool>,
    tip_notify: Arc<(Mutex<u64>, Condvar)>,
    shutdown: Arc<Shutdown>,
    workers: Arc<Workers>,
    datadir: PathBuf,
}

impl NodeHandle {
    pub fn request_shutdown(&self) {
        self.mining_enabled.store(false, Ordering::Release);
        self.shutdown.request();
        self.tip_notify.1.notify_all();

        let sessions = self
            .state
            .lock()
            .map(|g| g.sessions.all())
            .unwrap_or_default();
        for session in sessions {
            session.disconnect();
        }
    }

    pub fn shutdown(&self) -> anyhow::Result<()> {
        self.request_shutdown();

        // No new registered worker may appear after this barrier.
        self.workers.stop_accepting();
        self.workers.join_all_bounded(Duration::from_secs(15))?;

        // Persist only a fully loaded chain. During slow replay `state.chain`
        // is only a temporary preview/genesis chain and must never overwrite
        // the authoritative on-disk chain during shutdown.
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("node state lock poisoned during shutdown"))?;

        if !state.loading {
            state.persist()?;
        }
        state.persist_peers(&self.datadir);

        Ok(())
    }

    pub fn start(cfg: NodeConfig) -> anyhow::Result<Self> {
        if cfg.prune
            && cfg
                .mobile_listen
                .as_ref()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
        {
            anyhow::bail!(
                "a pruned node cannot serve the light API — phones scan from \
                 genesis and the bodies are gone. Run an archive node for \
                 --mobile-listen (seeds stay full)"
            );
        }
        let store = ChainStore::new(&cfg.datadir);
        // Own file, already validated: replay without proofs (seconds).
        // File changed or no record: full verify in the background, RPC/light
        // up immediately so a seed restart is not five minutes of 520s.
        let stored = store.blocks_path().exists();
        let trusted = store.is_own_file_trusted();
        let need_slow_replay = stored && !trusted;
        let preview = store.peek_meta();
        let mut chain = if need_slow_replay {
            Chain::new_fair(cfg.network)?
        } else {
            store.load_or_new(cfg.network)?
        };
        let prune_keep = if cfg.prune || chain.is_pruned() {
            Some(PRUNE_KEEP_BLOCKS)
        } else {
            None
        };
        if let Some(keep) = prune_keep {
            let dropped = chain.prune_keep(keep)?;
            if dropped > 0 {
                tracing::info!("pruned {dropped} old block bodies (keeping {keep})");
                store.save(&chain)?;
            }
        }
        let genesis_hex = preview
            .as_ref()
            .map(|(_, _, g)| g.clone())
            .unwrap_or_else(|| chain.genesis_hash.to_hex());
        if !stored {
            store.save(&chain)?;
        }
        let (preview_blocks, preview_tip) = preview
            .map(|(n, t, _)| (n, t))
            .unwrap_or_else(|| (chain.block_count(), chain.tip_hash().to_hex()));

        let mining_enabled = Arc::new(AtomicBool::new(cfg.mine));
        let shutdown = Arc::new(Shutdown::default());
        let workers = Arc::new(Workers::new());
        let tip_epoch = Arc::new(AtomicU64::new(0));
        let hashes_total = Arc::new(AtomicU64::new(0));
        let blocks_found = Arc::new(AtomicU64::new(0));
        let sessions = Arc::new(SessionPool::new());
        let tip_notify = Arc::new((Mutex::new(0u64), Condvar::new()));
        let mining_threads = Arc::new(AtomicUsize::new(initial_mining_threads()));

        let inner = NodeInner {
            chain,
            mempool: Mempool::default(),
            store,
            network: cfg.network,
            // Restored from peers.json so a peer added last session is
            // actually dialled this session. Without this they lived only
            // in `bootstrap`, and the sync loop never looked there — the
            // "peers survive a restart" fix wrote the file and then ignored
            // it on the way back in.
            peer_addrs: load_known_peers(&cfg.datadir).into_iter().collect(),
            miner: cfg.miner,
            // Built-in seeds first, then whatever the user configured, then
            // whatever this node knew last time it ran.
            bootstrap: cfg
                .network
                .seed_nodes()
                .iter()
                .map(|s| s.to_string())
                .chain(cfg.connect.iter().cloned())
                .chain(load_known_peers(&cfg.datadir))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect(),
            listen_port: cfg
                .p2p_listen
                .rsplit(':')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or_else(|| cfg.network.default_p2p_port()),
            introducer: cfg.introducer,
            archive_peers: HashSet::new(),
            mining_enabled: Arc::clone(&mining_enabled),
            tip_epoch: Arc::clone(&tip_epoch),
            hashes_total: Arc::clone(&hashes_total),
            blocks_found: Arc::clone(&blocks_found),
            started_at: now_unix(),
            branch: HashMap::new(),
            best_peer_height: 0,
            best_peer_seen: 0,
            // Not zero: `now − 0` is already older than the catch-up window,
            // so a freshly opened wallet would mine on a stale tip the moment
            // someone pressed Start — the exact case this field exists to stop.
            behind_since: now_unix(),
            peer_agents: HashMap::new(),
            session_height: HashMap::new(),
            reachable_listen: HashMap::new(),
            probed_listen: HashMap::new(),
            upnp_status: None,
            peer_agent_seen: HashMap::new(),
            loading: need_slow_replay,
            preview_blocks,
            preview_total: 0,
            preview_tip,
            last_dial_error: None,
            ibd_from: 0,
            ibd_buffer: BTreeMap::new(),
            reorg_in_flight: Arc::new(AtomicBool::new(false)),
            last_reorg_fetch: HashMap::new(),
            relay_floor_active: false,
            invalid_branch_until: HashMap::new(),
            last_wall_tick: AtomicU64::new(now_unix()),
            confirmed_peers: HashSet::new(),
            suppressed_peers: HashSet::new(),
            inbound_peer_addrs: HashMap::new(),
            stalled_on_fork: AtomicBool::new(false),
            fork_rewind: AtomicU64::new(0),
            mining_threads: Arc::clone(&mining_threads),
            hashrate_prev_total: AtomicU64::new(0),
            hashrate_hps: AtomicU64::new(0),
            mining_idle_reason: AtomicU8::new(0),
            sessions: Arc::clone(&sessions),
            workers: Arc::clone(&workers),
            tip_notify: Arc::clone(&tip_notify),
            proxy: parse_proxy_cfg(cfg.proxy.as_deref())?,
            last_tor_ok: Arc::new(AtomicBool::new(false)),
            stem_embargo: HashMap::new(),
            prune_keep,
        };
        let state: SharedState = Arc::new(Mutex::new(inner));

        rpc::spawn_rpc(
            cfg.rpc_listen.clone(),
            Arc::clone(&state),
            Arc::clone(&shutdown),
            Arc::clone(&workers),
        );
        if let Some(addr) = cfg.mobile_listen.clone().filter(|s| !s.is_empty()) {
            crate::mobile::spawn_mobile(
                addr,
                Arc::clone(&state),
                Arc::clone(&shutdown),
                Arc::clone(&workers),
            );
        }

        // HTTP directory only — fills the address book. Must not open P2P
        // sockets until the real chain is loaded, or we handshake at genesis.
        spawn_directory_bootstrap(
            Arc::clone(&state),
            cfg.network,
            cfg.peers_url.clone(),
            genesis_hex,
            Arc::clone(&shutdown),
            Arc::clone(&workers),
        );

        {
            let st = Arc::clone(&state);
            let datadir = cfg.datadir.clone();
            let stop = Arc::clone(&shutdown);
            let workers = Arc::clone(&workers);
            workers.spawn(move || loop {
                if stop.wait_timeout(Duration::from_secs(30)) {
                    break;
                }
                if let Ok(mut g) = st.lock() {
                    if !g.loading {
                        if let Err(e) = g.persist() {
                            tracing::warn!("persist: {e}");
                        }
                    }
                    g.persist_peers(&datadir);
                }
            });
        }

        {
            // Heartbeat for lid-close detection. Frozen with the rest of the
            // process during sleep; the first iteration after wake sees the
            // jump and clears the stale peer height before mining resumes.
            let st = Arc::clone(&state);
            let stop = Arc::clone(&shutdown);
            let workers = Arc::clone(&workers);
            workers.spawn(move || loop {
                if stop.wait_timeout(Duration::from_secs(1)) {
                    break;
                }
                let now = now_unix();
                if let Ok(mut g) = st.lock() {
                    let last = g.last_wall_tick.load(Ordering::Relaxed);
                    if now.saturating_sub(last) > SLEEP_GAP_SECS {
                        apply_clock_jump(&mut g);
                    } else {
                        g.last_wall_tick.store(now, Ordering::Relaxed);
                    }
                    let total = g.hashes_total.load(Ordering::Relaxed);
                    let prev = g.hashrate_prev_total.swap(total, Ordering::Relaxed);
                    g.hashrate_hps
                        .store(total.saturating_sub(prev), Ordering::Relaxed);
                }
            });
        }

        if need_slow_replay {
            let st = Arc::clone(&state);
            let listen = cfg.p2p_listen.clone();
            let mine = cfg.miner.is_some();
            let network = cfg.network;
            let datadir = cfg.datadir.clone();
            let stop = Arc::clone(&shutdown);
            let workers = Arc::clone(&workers);
            let child_workers = Arc::clone(&workers);
            workers.spawn(move || {
                tracing::info!("loading chain from disk — RPC and the light API are already up");
                let progress = {
                    let st = Arc::clone(&st);
                    let stop = Arc::clone(&stop);
                    move |done: u64, total: u64| {
                        if stop.is_requested() {
                            return;
                        }

                        if let Ok(mut g) = st.lock() {
                            if !stop.is_requested() && g.loading {
                                g.preview_blocks = done.max(1);
                                g.preview_total = total;
                            }
                        }
                    }
                };
                match ChainStore::new(&datadir).load_or_new_with_progress(network, progress) {
                    Ok(loaded) => {
                        if stop.is_requested() {
                            tracing::debug!("shutdown requested during chain replay");
                            return;
                        }

                        let blocks = loaded.block_count();
                        let tip = loaded.tip_hash().to_hex();
                        if let Ok(mut g) = st.lock() {
                            g.chain = loaded;
                            g.loading = false;
                            g.preview_blocks = blocks;
                            g.preview_tip = tip.clone();
                            g.ibd_from = next_needed_height(&g);
                            g.bump_tip();
                            let _ = g.persist();
                        }
                        if stop.is_requested() {
                            tracing::debug!("shutdown requested before opening P2P");
                            return;
                        }

                        tracing::info!("chain ready ({blocks} blocks, tip {tip}) — opening P2P");
                        spawn_p2p_plane(st, listen, mine, stop, child_workers);
                    }
                    Err(e) => {
                        if stop.is_requested() {
                            tracing::debug!("shutdown requested while chain replay was failing");
                            return;
                        }

                        tracing::error!("chain load failed: {e}");
                        if let Ok(mut g) = st.lock() {
                            if !stop.is_requested() {
                                g.last_dial_error = Some(format!("chain load: {e}"));
                            }
                        }
                    }
                }
            });
        } else {
            spawn_p2p_plane(
                Arc::clone(&state),
                cfg.p2p_listen.clone(),
                cfg.miner.is_some(),
                Arc::clone(&shutdown),
                Arc::clone(&workers),
            );
        }

        Ok(Self {
            state,
            mining_enabled,
            tip_notify,
            shutdown,
            workers,
            datadir: cfg.datadir,
        })
    }

    pub fn genesis_hex(&self) -> String {
        self.state.lock().unwrap().chain.genesis_hash.to_hex()
    }

    pub fn set_mining(&self, on: bool) {
        self.mining_enabled.store(on, Ordering::SeqCst);
    }

    pub fn is_mining(&self) -> bool {
        self.mining_enabled.load(Ordering::SeqCst)
    }

    pub fn set_mining_threads(&self, n: usize) {
        let n = n.clamp(1, MAX_MINING_THREADS);
        if let Ok(g) = self.state.lock() {
            g.mining_threads.store(n, Ordering::SeqCst);
            tracing::info!("mining threads set to {n}");
        }
    }

    /// GPU mining on/off. Ignored when [`GPU_AVAILABLE`] is false.
    pub fn set_gpu_mining(&self, on: bool) {
        GPU_MINING.store(on && GPU_AVAILABLE, Ordering::SeqCst);
        tracing::info!(
            "GPU mining {}",
            if on && GPU_AVAILABLE { "on" } else { "off" }
        );
    }

    pub fn gpu_mining(&self) -> bool {
        GPU_MINING.load(Ordering::SeqCst)
    }

    pub fn mining_threads(&self) -> usize {
        self.state
            .lock()
            .ok()
            .map(|g| g.mining_threads.load(Ordering::Relaxed).max(1))
            .unwrap_or(1)
    }

    /// Drop the local chain file and start IBD again. Wallet keys stay.
    ///
    /// Used when a fork is deeper than [`nightfall_consensus::MAX_REORG_DEPTH`]:
    /// the node cannot adopt the heavier branch, so the only way onto the
    /// live tip is to throw away the chain file and download it. Coinbase on
    /// the abandoned branch is gone either way. The old file is kept under
    /// `chain-backup-<stamp>/` and the datadir keeps its storage format.
    pub fn resync_chain(&self) -> anyhow::Result<PathBuf> {
        self.mining_enabled.store(false, Ordering::SeqCst);
        let (sessions, backup) = {
            let mut g = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("node state lock poisoned"))?;
            if g.loading {
                anyhow::bail!("chain is still loading from disk");
            }
            let stamp = now_unix();
            let dir = g.store.dir.clone();
            let fmt = g.store.format();
            let blocks = g.store.blocks_path();
            let meta = g.store.meta_path();
            let backup = dir.join(format!("chain-backup-{stamp}"));
            fs::create_dir_all(&backup)?;
            if blocks.exists() {
                // Back it up under its own name. A binary file called
                // blocks.jsonl is a trap for whoever opens the backup later.
                fs::rename(&blocks, backup.join(fmt.file_name()))?;
                // An empty file of the same name keeps this datadir in the
                // format it was already in. Without it the directory looks
                // brand new, and a resync would quietly change the disk
                // format underneath an operator who only asked to resync.
                fs::write(&blocks, b"")?;
            }
            if meta.exists() {
                fs::rename(&meta, backup.join("chain-meta.json"))?;
            }

            let scan = g.store.checkpoint_scan_archive_path();

            if scan.exists() {
                fs::rename(&scan, backup.join("checkpoint-wallet-v3.bin"))?;
            }

            g.chain = Chain::new_fair(g.network)?;
            g.store.save(&g.chain)?;
            g.branch.clear();
            g.ibd_buffer.clear();
            g.ibd_from = 0;
            g.stalled_on_fork.store(false, Ordering::SeqCst);
            g.fork_rewind.store(0, Ordering::SeqCst);
            g.best_peer_height = 0;
            g.best_peer_seen = 0;
            g.behind_since = now_unix();
            g.mempool = Mempool::default();
            g.bump_tip();
            (g.sessions.all(), backup)
        };
        for sess in sessions {
            let _ = sess.send(&nightfall_p2p::PeerMsg::GetBlocks {
                from_height: 0,
                limit: nightfall_p2p::MAX_BLOCKS_PER_REQUEST,
            });
        }
        tracing::info!(
            "chain file moved aside — IBD from genesis, backup {}",
            backup.display()
        );
        Ok(backup)
    }

    /// Ask the router to forward the P2P port (UPnP), and keep it forwarded
    /// until the node stops. Off unless called. Refused when the node dials
    /// through a proxy or runs under privacy lockdown: a node that hides its
    /// address must not publish it through the router either.
    pub fn enable_upnp(&self) {
        let (proxy, port) = match self.state.lock() {
            Ok(g) => (g.proxy.is_some(), g.listen_port),
            Err(_) => return,
        };
        if proxy || nightfall_p2p::privacy_lockdown_enabled() {
            if let Ok(mut g) = self.state.lock() {
                g.set_upnp_status(Some("off: this node keeps its address private".into()));
            }
            return;
        }
        crate::upnp::spawn(
            Arc::clone(&self.state),
            port,
            Arc::clone(&self.shutdown),
            Arc::clone(&self.workers),
        );
    }

    /// Whether this node may fetch the chain archive over plain HTTPS: not
    /// under privacy lockdown, and not when it dials its peers through a
    /// proxy. See [`crate::bootstrap`].
    pub fn direct_downloads_allowed(&self) -> bool {
        crate::bootstrap::allowed()
            && self
                .state
                .lock()
                .map(|g| g.proxy.is_none())
                .unwrap_or(false)
    }

    /// Checkpoints may only replace a fresh mainnet genesis.
    pub fn can_adopt_checkpoint_snapshot(&self) -> bool {
        self.state
            .lock()
            .map(|g| {
                !g.loading
                    && g.network == NetworkId::Mainnet
                    && !g.chain.is_pruned()
                    && g.chain.block_count() <= 1
                    && !self.shutdown.is_requested()
                    && !self.mining_enabled.load(Ordering::SeqCst)
                    && !g.store.checkpoint_counts_unknown()
            })
            .unwrap_or(false)
    }

    /// Validate in isolation before changing any live chain file.
    pub fn adopt_checkpoint_snapshot(&self, source: &std::path::Path) -> anyhow::Result<u64> {
        use nightfall_storage::{sync_dir, CHECKPOINT_IMPORT_JOURNAL};
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};

        anyhow::ensure!(
            self.can_adopt_checkpoint_snapshot(),
            "checkpoint fast start is only available on a fresh mainnet chain"
        );

        let stage = self.datadir.join(format!(
            ".checkpoint-stage-{}-{}",
            std::process::id(),
            now_unix()
        ));

        fs::create_dir(&stage)?;

        let result = (|| -> anyhow::Result<u64> {
            let staged = ChainStore::new(&stage);
            let candidate = staged.import_checkpoint_snapshot(source, NetworkId::Mainnet)?;

            let original = staged.checkpoint_scan_archive_path();
            let target = self.datadir.join("checkpoint-wallet-v3.bin");
            let pending = self.datadir.join("checkpoint-wallet-v3.bin.pending");

            anyhow::ensure!(
                !target.exists() && !pending.exists(),
                "an existing checkpoint scan archive must not be overwritten"
            );

            let mut reader = fs::File::open(&original)?;
            let mut writer = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending)?;

            let mut expected = Sha256::new();
            let mut buffer = [0u8; 128 * 1024];

            loop {
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                expected.update(&buffer[..n]);
                writer.write_all(&buffer[..n])?;
            }

            writer.sync_all()?;
            drop(writer);

            let mut actual = Sha256::new();
            let mut copied = fs::File::open(&pending)?;

            loop {
                let n = copied.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                actual.update(&buffer[..n]);
            }

            anyhow::ensure!(
                expected.finalize() == actual.finalize(),
                "copied checkpoint wallet archive changed on disk"
            );

            let mut g = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("node lock poisoned"))?;

            anyhow::ensure!(
                !g.loading
                    && !g.chain.is_pruned()
                    && g.chain.block_count() <= 1
                    && g.network == NetworkId::Mainnet
                    && !self.shutdown.is_requested()
                    && !self.mining_enabled.load(Ordering::SeqCst),
                "node advanced or is shutting down during checkpoint preparation"
            );

            g.store.refuse_if_interrupted_recovery()?;

            anyhow::ensure!(
                !g.store.checkpoint_counts_unknown(),
                "an existing checkpoint marker must not be replaced"
            );

            let marker = self.datadir.join(CHECKPOINT_IMPORT_JOURNAL);

            let commit = (|| -> anyhow::Result<()> {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)?;

                file.write_all(
                    b"checkpoint fast-start adoption in progress
",
                )?;

                file.sync_all()?;
                sync_dir(&self.datadir)?;

                g.store.save(&candidate)?;
                fs::rename(&pending, &target)?;

                for path in [
                    g.store.blocks_path(),
                    g.store.headers_path(),
                    g.store.horizon_path(),
                    g.store.meta_path(),
                    target.clone(),
                ] {
                    fs::File::open(&path)?.sync_all()?;
                }

                sync_dir(&self.datadir)?;

                anyhow::ensure!(
                    g.store.is_own_file_trusted(),
                    "installed checkpoint lacks a valid local storage seal"
                );

                fs::remove_file(&marker)?;
                sync_dir(&self.datadir)?;

                Ok(())
            })();

            if let Err(error) = commit {
                // Never continue mining or persisting a partial import.
                g.loading = true;
                self.mining_enabled.store(false, Ordering::SeqCst);
                self.shutdown.request();
                return Err(error);
            }

            g.chain = candidate;
            g.branch.clear();
            g.ibd_buffer.clear();
            g.ibd_from = next_needed_height(&g);
            g.mempool = Mempool::default();
            g.bump_tip();

            let blocks = g.chain.block_count();
            let next = next_needed_height(&g);
            let peers = g.sessions.all();

            drop(g);

            for peer in peers {
                let _ = peer.send(&nightfall_p2p::PeerMsg::GetBlocks {
                    from_height: next,
                    limit: nightfall_p2p::MAX_BLOCKS_PER_REQUEST,
                });
            }

            Ok(blocks)
        })();

        let _ = fs::remove_dir_all(&stage);

        if !self.datadir.join(CHECKPOINT_IMPORT_JOURNAL).exists() {
            let _ = fs::remove_file(self.datadir.join("checkpoint-wallet-v3.bin.pending"));
        }

        result
    }

    /// Validate the chain file in `import_dir` and, if it is ahead of what
    /// this node has, continue from it.
    ///
    /// `import_dir` is a directory holding one `blocks.bin`, as
    /// [`crate::bootstrap::download`] leaves it. The file is loaded exactly
    /// as a chain file found in the datadir with no validation record would
    /// be: nothing in it is taken on trust (see
    /// `Chain::replay_foreign_blocks`). That runs with the node's lock
    /// released, so the node keeps serving and syncing meanwhile.
    ///
    /// The switch itself is refused unless the archive carries more work than
    /// the chain already here, so this can never move a node backwards or
    /// replace a longer history with a shorter one. On success the new chain
    /// is written to the datadir with this installation's validation record,
    /// and the peers are asked for whatever comes after it.
    ///
    /// Returns the number of blocks now held. `on_progress` receives
    /// `(blocks checked, blocks in the archive)`.
    pub fn adopt_chain_archive(
        &self,
        import_dir: &std::path::Path,
        on_progress: impl FnMut(u64, u64),
    ) -> anyhow::Result<u64> {
        let network = {
            let g = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("node state lock poisoned"))?;
            if g.loading {
                anyhow::bail!("chain is still loading from disk");
            }
            g.network
        };

        let candidate =
            ChainStore::new(import_dir).load_or_new_with_progress(network, on_progress)?;
        if candidate.block_count() == 0 {
            anyhow::bail!("the archive holds no blocks");
        }
        if self.shutdown.is_requested() {
            anyhow::bail!("the node is shutting down");
        }

        let (sessions, blocks, next) = {
            let mut g = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("node state lock poisoned"))?;
            if g.loading {
                anyhow::bail!("chain is still loading from disk");
            }
            if candidate.total_work <= g.chain.total_work {
                anyhow::bail!(
                    "the archive is not ahead of the chain this node already has \
                     ({} blocks here, {} in the archive)",
                    g.chain.block_count(),
                    candidate.block_count()
                );
            }
            g.chain = candidate;
            g.branch.clear();
            g.ibd_buffer.clear();
            g.ibd_from = next_needed_height(&g);
            g.stalled_on_fork.store(false, Ordering::SeqCst);
            g.fork_rewind.store(0, Ordering::SeqCst);
            g.behind_since = now_unix();
            // Whatever was waiting was checked against the old tip.
            g.mempool = Mempool::default();
            g.bump_tip();
            g.persist()?;

            if !g.chain.is_pruned() {
                let scan = g.store.checkpoint_scan_archive_path();
                if scan.exists() {
                    fs::remove_file(scan)?;
                }
            }

            (
                g.sessions.all(),
                g.chain.block_count(),
                next_needed_height(&g),
            )
        };
        for sess in sessions {
            let _ = sess.send(&nightfall_p2p::PeerMsg::GetBlocks {
                from_height: next,
                limit: nightfall_p2p::MAX_BLOCKS_PER_REQUEST,
            });
        }
        tracing::info!("continuing from a chain archive: {blocks} blocks, next height {next}");
        Ok(blocks)
    }

    pub fn shared(&self) -> SharedState {
        Arc::clone(&self.state)
    }

    /// Add a peer to dial. Returns an error for anything that is not a usable
    /// `host:port`, so a typo surfaces immediately instead of silently doing
    /// nothing.
    pub fn add_peer(&self, addr: &str) -> anyhow::Result<()> {
        let addr = addr.trim();
        if !looks_like_dial_target(addr) {
            anyhow::bail!("enter an address as host:port");
        }
        // Through Tor we must not touch the system resolver — that is the
        // DNS leak Dandelion cannot fix. Clearnet still fails fast here.
        let using_proxy = self
            .state
            .lock()
            .ok()
            .and_then(|g| g.proxy.clone())
            .is_some();
        // A manual lookup must not bypass the privacy policy.
        if !using_proxy && nightfall_p2p::privacy_lockdown_enabled() {
            anyhow::bail!("privacy lockdown: configure SOCKS5 before adding a peer");
        }

        if !using_proxy {
            use std::net::ToSocketAddrs;
            let resolved = addr
                .to_socket_addrs()
                .map_err(|e| anyhow::anyhow!("{addr} is not reachable: {e}"))?
                .next()
                .ok_or_else(|| anyhow::anyhow!("{addr} resolved to nothing"))?;
            let _ = resolved;
        }

        let mut g = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("node state lock poisoned"))?;
        if g.peer_addrs.len() >= MAX_PEERS {
            anyhow::bail!("peer limit reached");
        }
        g.suppressed_peers.remove(addr);
        g.peer_addrs.insert(addr.to_string());
        if !g.bootstrap.iter().any(|a| a == addr) {
            g.bootstrap.push(addr.to_string());
        }
        tracing::info!("peer added: {addr}");
        Ok(())
    }

    /// Stop dialling a peer and close an existing outbound session to it.
    ///
    /// Removing the address from every dial source is important: closing the
    /// socket alone would let the outbound supervisor reconnect immediately.
    /// A later `add_peer` call can explicitly enable the peer again.
    pub fn remove_peer(&self, addr: &str) -> anyhow::Result<bool> {
        let addr = addr.trim();
        if !looks_like_dial_target(addr) {
            anyhow::bail!("enter an address as host:port");
        }

        let (removed, sessions) = {
            let mut g = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("node state lock poisoned"))?;

            let newly_suppressed = g.suppressed_peers.insert(addr.to_string());
            let removed = g.peer_addrs.remove(addr) | g.confirmed_peers.remove(addr) | {
                let before = g.bootstrap.len();
                g.bootstrap.retain(|a| a != addr);
                g.bootstrap.len() != before
            };

            let mut sessions = Vec::new();

            if let Some(session) = g.sessions.get(&outbound_key(addr)) {
                sessions.push(session);
            }

            let inbound_keys: Vec<String> = g
                .inbound_peer_addrs
                .iter()
                .filter(|(_, peer_addr)| peer_addr.as_str() == addr)
                .map(|(key, _)| key.clone())
                .collect();

            for key in inbound_keys {
                if let Some(session) = g.sessions.get(&key) {
                    sessions.push(session);
                }
            }

            (removed || newly_suppressed, sessions)
        };

        let had_sessions = !sessions.is_empty();
        for session in sessions {
            session.disconnect();
        }

        if removed || had_sessions {
            tracing::info!("peer removed: {addr}");
        }

        Ok(removed || had_sessions)
    }

    /// Addresses this node will dial.
    pub fn peers(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| {
                let mut v = g.dialable_peers();
                v.sort();
                v
            })
            .unwrap_or_default()
    }

    pub fn status_snapshot(&self) -> anyhow::Result<StatusSnap> {
        let mut g = self.state.lock().unwrap();
        let loading = g.loading;
        let blocks = if loading {
            g.preview_blocks
        } else {
            g.chain.block_count()
        };
        let tip = if loading && !g.preview_tip.is_empty() {
            g.preview_tip.clone()
        } else {
            g.chain.tip_hash().to_hex()
        };
        let tip_height = if loading {
            g.preview_blocks.saturating_sub(1)
        } else {
            g.chain.tip_height().map(|h| h.0).unwrap_or(0)
        };
        let tip_time = if loading {
            0
        } else {
            g.chain
                .headers
                .last()
                .map(|h| h.timestamp_unix)
                .or_else(|| g.chain.blocks.last().map(|b| b.header.timestamp_unix))
                .unwrap_or(0)
        };
        let peer_versions = g.recent_peer_versions(now_unix());
        let reachable_nodes = g.reachable_node_count(now_unix());
        let upnp = g.upnp_status.clone();
        let stalled = g.stalled_on_fork.load(Ordering::SeqCst);
        let reorging = g.reorg_in_flight.load(Ordering::SeqCst);
        let fork_rewind = g.fork_rewind.load(Ordering::Relaxed);
        let best_peer_height = g.best_peer_height;
        let catchup = if loading { None } else { catchup_behind(&g) };
        let mining_on = g.mining_enabled.load(Ordering::SeqCst);
        Ok(StatusSnap {
            blocks,
            loading_total: g.preview_total,
            tip,
            peers: g.peer_addrs.len(),
            mempool: g.mempool.len(),
            mining: mining_on,
            minted: g.chain.ledger.supply.total_minted_darks,
            burned_fees: g.chain.ledger.supply.total_burned_darks,
            difficulty: g.chain.next_difficulty(),
            total_work: g.chain.total_work,
            utxos: g.chain.ledger.utxos.len(),
            utxo_root: g.chain.committed_utxo_root().to_hex(),
            supply_ok: !loading && g.chain.verify_supply().is_ok(),
            hashes_total: g.hashes_total.load(Ordering::Relaxed),
            blocks_found: g.blocks_found.load(Ordering::Relaxed),
            tip_height,
            coinbase_maturity: g.chain.ledger.coinbase_maturity,
            kernels: g.chain.ledger.kernels.count,
            counts_verified: !g.store.checkpoint_counts_unknown(),
            started_at: g.started_at,
            blocks_behind: catchup.unwrap_or(0),
            live_peers: g.sessions.len(),
            tor_proxy: g.proxy.is_some() && g.last_tor_ok.load(Ordering::Relaxed),
            dandelion: true,
            last_dial_error: g.last_dial_error.clone(),
            loading,
            tip_time,
            peer_versions,
            stalled_on_fork: stalled,
            reorg_in_flight: reorging,
            best_peer_height,
            fork_rewind,
            mining_idle: if !mining_on {
                ""
            } else {
                match g.mining_idle_reason.load(Ordering::Relaxed) {
                    1 => "waiting to catch up with the network",
                    2 => "the chain will not give this node a block template",
                    _ => "",
                }
            },
            hashrate: if mining_on {
                g.hashrate_hps.load(Ordering::Relaxed)
            } else {
                0
            },
            mining_threads: g.mining_threads.load(Ordering::Relaxed),
            pruned: g.chain.is_pruned(),
            prune_height: g.chain.first_height,
            reachable_nodes,
            upnp,
            sync_hold: if loading {
                SyncHold::Synced
            } else {
                classify_sync_hold(
                    stalled,
                    reorging,
                    fork_rewind,
                    tip_height,
                    best_peer_height,
                    catchup,
                )
            },
        })
    }

    /// Turn prune on. Cannot be turned off without a resync — the bodies
    /// are gone. A node that is already pruned stays pruned.
    pub fn set_prune(&self, on: bool) -> anyhow::Result<()> {
        let mut g = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("node state lock poisoned"))?;
        if !on && g.chain.is_pruned() {
            anyhow::bail!(
                "already pruned — resync the chain from an archive node to store full history again"
            );
        }
        g.prune_keep = if on || g.chain.is_pruned() {
            Some(PRUNE_KEEP_BLOCKS)
        } else {
            None
        };
        if on {
            g.persist()?;
        }
        Ok(())
    }

    /// Change the outbound SOCKS5 proxy. Existing sockets stay up; new dials
    /// use the new value. Empty string clears it.
    pub fn set_proxy(&self, proxy: Option<&str>) -> anyhow::Result<()> {
        let parsed = parse_proxy_cfg(proxy)?;
        let mut g = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("node state lock poisoned"))?;
        g.proxy = parsed;
        Ok(())
    }

    pub fn proxy_addr(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.proxy.as_ref().map(|p| p.addr.clone()))
    }

    /// Sleep until the tip moves, or `timeout` elapses. Returns the current
    /// generation so the caller can wait again without missing a bump.
    pub fn wait_tip_change(&self, seen: u64, timeout: Duration) -> u64 {
        let (lock, cv) = &*self.tip_notify;
        let Ok(guard) = lock.lock() else {
            return seen;
        };
        if *guard != seen {
            return *guard;
        }
        match cv.wait_timeout(guard, timeout) {
            Ok((g, _)) => *g,
            Err(_) => seen,
        }
    }

    pub fn tip_generation(&self) -> u64 {
        self.tip_notify.0.lock().map(|g| *g).unwrap_or(0)
    }
}

// -------------------------------------------------------- live sessions ---

/// How many non-seed addresses we will dial at once. A `peers.json` stuffed
/// with Tor exits used to launch one thread per line and leave 50+ sockets
/// in SYN_SENT — the seed, one hop away, starved.
pub const MAX_OUTBOUND_EXTRA: usize = 6;
const DIAL_GIVE_UP: u32 = 5;

fn spawn_outbound_supervisor(state: SharedState, shutdown: Arc<Shutdown>, workers: Arc<Workers>) {
    let child_workers = Arc::clone(&workers);
    workers.spawn(move || {
        let launched: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        loop {
            if shutdown.is_requested() {
                break;
            }

            let targets = outbound_targets(&state);
            for addr in targets {
                {
                    let mut live = launched.lock().unwrap();
                    if live.contains(&addr) {
                        continue;
                    }
                    live.insert(addr.clone());
                }
                let st = Arc::clone(&state);
                let slot = Arc::clone(&launched);
                let stop = Arc::clone(&shutdown);
                let child_workers = Arc::clone(&child_workers);
                let connection_workers = Arc::clone(&child_workers);
                child_workers.spawn(move || {
                    stay_connected(st, addr.clone(), stop, connection_workers);
                    if let Ok(mut live) = slot.lock() {
                        live.remove(&addr);
                    }
                });
            }
            if shutdown.wait_timeout(Duration::from_secs(2)) {
                break;
            }
        }
    });
}

fn outbound_targets(state: &SharedState) -> Vec<String> {
    let Ok(g) = state.lock() else {
        return Vec::new();
    };
    let seeds: Vec<String> = g
        .network
        .seed_nodes()
        .iter()
        .map(|s| s.to_string())
        .chain(g.bootstrap.iter().cloned())
        .collect();
    let confirmed: Vec<String> = g.confirmed_peers.iter().cloned().collect();
    let gossip: Vec<String> = g.peer_addrs.iter().cloned().collect();
    outbound_dial_list(&seeds, &confirmed, &gossip, MAX_OUTBOUND_EXTRA)
}

/// Seeds first, then peers that already shook hands, then a short gossip
/// tail. Unbounded gossip is how a laptop spent its sockets on relays that
/// will never speak Nightfall.
pub fn outbound_dial_list(
    seeds: &[String],
    confirmed: &[String],
    gossip: &[String],
    max_extra: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in seeds {
        if !out.contains(s) {
            out.push(s.clone());
        }
    }
    let mut extra = 0usize;
    for a in confirmed.iter().chain(gossip.iter()) {
        if extra >= max_extra {
            break;
        }
        if out.contains(a) {
            continue;
        }
        out.push(a.clone());
        extra += 1;
    }
    out
}

/// Addresses worth writing to disk: compiled-in seeds and peers that
/// actually completed a handshake. Gossip is kept in memory for this
/// session only.
pub fn peers_to_remember(
    seeds: impl IntoIterator<Item = String>,
    confirmed: impl IntoIterator<Item = String>,
) -> Vec<String> {
    seeds
        .into_iter()
        .chain(confirmed)
        .collect::<HashSet<_>>()
        .into_iter()
        .take(MAX_PEERS)
        .collect()
}

fn stay_connected(
    state: SharedState,
    addr: String,
    shutdown: Arc<Shutdown>,
    workers: Arc<Workers>,
) {
    let mut backoff = Duration::from_millis(250);
    let mut fails = 0u32;
    let is_seed = {
        let Ok(g) = state.lock() else {
            return;
        };
        g.network.seed_nodes().iter().any(|s| *s == addr) || g.bootstrap.iter().any(|s| s == &addr)
    };
    loop {
        if shutdown.is_requested() {
            return;
        }

        if state
            .lock()
            .map(|g| g.suppressed_peers.contains(&addr))
            .unwrap_or(true)
        {
            return;
        }

        match open_outbound_session(&state, &addr, &shutdown, &workers) {
            Ok(()) => {
                backoff = Duration::from_millis(250);
                fails = 0;
                if let Ok(mut g) = state.lock() {
                    g.last_dial_error = None;
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if state
                    .lock()
                    .map(|g| g.suppressed_peers.contains(&addr))
                    .unwrap_or(true)
                {
                    return;
                }
                if !msg.contains("self-dial") {
                    if let Ok(mut g) = state.lock() {
                        g.last_dial_error = Some(format!("{addr}: {msg}"));
                    }
                }
                if msg.contains("genesis mismatch")
                    || msg.contains("network mismatch")
                    || msg.contains("self-dial")
                {
                    if msg.contains("genesis") || msg.contains("network") {
                        if let Ok(mut g) = state.lock() {
                            g.forget_incompatible(&addr);
                        }
                    }
                    tracing::info!("outbound {addr} abandoned: {msg}");
                    return;
                }
                fails = fails.saturating_add(1);
                if !is_seed && fails >= DIAL_GIVE_UP {
                    if let Ok(mut g) = state.lock() {
                        g.peer_addrs.remove(&addr);
                    }
                    tracing::debug!("outbound {addr}: giving up after {fails} failures");
                    return;
                }
                tracing::debug!("outbound {addr}: {e}");
            }
        }
        if shutdown.wait_timeout(backoff) {
            return;
        }
        backoff = (backoff * 2).min(Duration::from_secs(8));
    }
}

fn is_self_connection(stream: &TcpStream, listen_port: u16) -> bool {
    match (stream.local_addr(), stream.peer_addr()) {
        (Ok(local), Ok(peer)) => local.ip() == peer.ip() && peer.port() == listen_port,
        _ => false,
    }
}

fn open_outbound_session(
    state: &SharedState,
    addr: &str,
    shutdown: &Arc<Shutdown>,
    workers: &Arc<Workers>,
) -> anyhow::Result<()> {
    let proxy = state.lock().ok().and_then(|g| g.proxy.clone());
    let (mut stream, used_tor) = connect_peer_via(addr, 8_000, proxy.as_ref())?;
    let pending_socket = shutdown.track_socket(&stream)?;

    if let Ok(g) = state.lock() {
        g.last_tor_ok.store(used_tor, Ordering::Relaxed);
    }
    prepare_live_socket(&stream)?;

    let (network, genesis, our_h, next, tip, port, our_pruned, our_first) = {
        let g = state.lock().unwrap();
        (
            g.network,
            g.chain.genesis_hash,
            g.chain.tip_height().map(|h| h.0).unwrap_or(0),
            next_needed_height(&g),
            g.chain.tip_hash(),
            g.listen_port,
            g.chain.is_pruned(),
            g.chain.first_height,
        )
    };

    if is_self_connection(&stream, port) {
        anyhow::bail!("self-dial");
    }

    let intro = handshake(
        &mut stream,
        network,
        genesis,
        our_h,
        tip,
        port,
        our_pruned,
        our_first,
    )?;
    let (peer_h, peer_tip) = (intro.height, intro.tip.clone());
    note_peer_height(state, peer_h);
    // Remember who can answer for the whole chain. A pruned peer relays new
    // blocks perfectly well and cannot help anybody catch up.
    {
        let mut g = state.lock().unwrap();
        if intro.is_archive() {
            g.archive_peers.insert(addr.to_string());
        } else {
            g.archive_peers.remove(addr);
        }
    }
    {
        let mut g = state.lock().unwrap();
        g.mark_confirmed(addr.to_string());
        g.note_reachable(addr, now_unix());
    }

    let write_clone = stream.try_clone()?;
    let sess = {
        let mut g = state.lock().unwrap();
        if g.suppressed_peers.contains(addr) {
            anyhow::bail!("peer removed");
        }
        let key = outbound_key(addr);
        g.session_height.insert(key.clone(), peer_h);
        g.sessions.insert(key, write_clone, true, intro.compact)
    };

    drop(pending_socket);

    tracing::info!("outbound session {addr} height={peer_h}");

    // Catch up on this socket before we sit in the read loop. A NAT wallet
    // that just opened Core is often tens of blocks behind; one GetBlocks
    // here, then the loop chains pages if the peer is still ahead. Claim a
    // unique slice so two new outbound peers do not fetch the same page.
    if peer_covers_height(peer_h, next) || peer_tip != tip.to_hex() {
        let from_height = {
            let mut g = state.lock().unwrap();
            claim_ibd_from(&mut g)
        };
        let _ = sess.send(&PeerMsg::GetBlocks {
            from_height,
            limit: MAX_BLOCKS_PER_REQUEST,
        });
    } else if peer_h < our_h {
        // They are behind us. Push from their tip on this same session —
        // do not do request/response on it, the read loop is about to own
        // the socket. A fork is handled when the first pushed block fails
        // to connect and `consider_branch` runs on their side.
        push_blocks_via_session(state, &sess, peer_h, addr);
    }

    let mut reader = BufReader::new(stream);
    let result = peer_io_loop(&mut reader, &sess, state, addr, peer_h, shutdown, workers);
    if let Ok(mut g) = state.lock() {
        let key = outbound_key(addr);
        g.sessions.remove(&key);
        g.session_height.remove(&key);
    }
    result
}

/// Height of the next block this chain will accept. 0 on an empty node.
fn next_needed_height(inner: &NodeInner) -> u64 {
    inner
        .chain
        .tip_height()
        .map(|h| h.0.saturating_add(1))
        .unwrap_or(0)
}

const IBD_PAGE: u64 = MAX_BLOCKS_PER_REQUEST as u64;
/// Do not run more than this many heights ahead of our tip. Lost pages
/// rewind the claim pointer by re-requesting `next`.
const IBD_MAX_AHEAD: u64 = IBD_PAGE * 4;

/// Next GetBlocks start height. Two live peers therefore fetch different
/// 128-block slices instead of the same one twice.
fn next_ibd_claim(next_needed: u64, ibd_from: &mut u64) -> u64 {
    if *ibd_from < next_needed {
        *ibd_from = next_needed;
    }
    if *ibd_from >= next_needed.saturating_add(IBD_MAX_AHEAD) {
        return next_needed;
    }
    let from = *ibd_from;
    *ibd_from = from.saturating_add(IBD_PAGE);
    from
}

fn claim_ibd_from(inner: &mut NodeInner) -> u64 {
    let next = next_needed_height(inner);
    next_ibd_claim(next, &mut inner.ibd_from)
}

/// A wire-size-limited response may contain far fewer than IBD_PAGE blocks.
/// In that case the claim cursor's 128-height stride creates a hole even
/// though the serving peer has more blocks. Recover the exact successor now,
/// instead of waiting for four speculative pages and their timeouts. The next
/// page still goes through normal consensus validation.
fn next_ibd_claim_after_short_page(next_needed: u64, ibd_from: &mut u64) -> u64 {
    *ibd_from = next_needed;
    next_ibd_claim(next_needed, ibd_from)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IbdPage {
    Applied(usize),
    Buffered,
    Duplicate,
    Rejected,
}

/// One page of blocks from a peer, with whatever proof of work was already
/// hashed for it. A page waiting in the buffer keeps its verdicts, so the
/// hashing done when it arrived is not repeated when the hole fills.
struct IbdBatch {
    blocks: Vec<Block>,
    verdicts: Vec<Option<PowVerdict>>,
}

/// Hash a page's proof of work on all cores, before taking the state lock.
///
/// Applying a page used to hash each block under the lock, one after the
/// other: about 11 ms a block, 1.4 s a page, on a single core while the rest
/// sat idle. The hash depends only on the header, so it is done here first.
/// Every other rule still runs in order under the lock.
///
/// One page at a time: with several peers delivering at once, each starting
/// its own set of workers would only make them fight over the same cores and
/// hold 32 MiB per worker per peer.
fn precheck_ibd_page(state: &SharedState, blocks: Vec<Block>) -> IbdBatch {
    static ONE_PAGE_AT_A_TIME: Mutex<()> = Mutex::new(());

    let wanted = state.lock().ok().and_then(|g| {
        let next = next_needed_height(&g);
        let last = blocks.last().map(|b| b.header.height.0)?;
        // A page entirely behind our tip is a duplicate. Do not hash it.
        (last >= next).then(|| g.chain.pow_params())
    });
    let verdicts = match wanted {
        Some(params) => {
            let _lane = ONE_PAGE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
            precheck_pow(&blocks, params, default_threads())
        }
        None => Vec::new(),
    };
    IbdBatch { blocks, verdicts }
}

fn apply_ibd_page(inner: &mut NodeInner, page: IbdBatch, now: u64) -> IbdPage {
    let IbdBatch { blocks, verdicts } = page;
    let Some(start) = blocks.first().map(|b| b.header.height.0) else {
        return IbdPage::Duplicate;
    };
    let next = next_needed_height(inner);
    if start > next {
        inner
            .ibd_buffer
            .insert(start, IbdBatch { blocks, verdicts });
        while inner.ibd_buffer.len() > 8 {
            if let Some(k) = inner.ibd_buffer.keys().next_back().copied() {
                inner.ibd_buffer.remove(&k);
            }
        }
        return IbdPage::Buffered;
    }
    let last_h = blocks.last().map(|b| b.header.height.0).unwrap_or(start);
    if last_h < next {
        return IbdPage::Duplicate;
    }
    // A page that overlaps our tip starts with blocks we already hold. The
    // chain rejects those on height, as before; the verdicts stay aligned
    // with `blocks` by index either way.
    let mut applied = inner
        .chain
        .try_ingest_blocks_prechecked(blocks, &verdicts, now)
        .unwrap_or_default();
    loop {
        let n = next_needed_height(inner);
        let Some(page) = inner.ibd_buffer.remove(&n) else {
            break;
        };
        match inner
            .chain
            .try_ingest_blocks_prechecked(page.blocks, &page.verdicts, now)
        {
            Ok(k) if k > 0 => applied += k,
            _ => break,
        }
    }
    let now_next = next_needed_height(inner);
    if now_next > inner.ibd_from {
        inner.ibd_from = now_next;
    }
    if applied > 0 {
        IbdPage::Applied(applied)
    } else if now_next > next {
        IbdPage::Duplicate
    } else if start == next {
        IbdPage::Rejected
    } else {
        IbdPage::Duplicate
    }
}

const REORG_FETCH_COOLDOWN_SECS: u64 = 15;
/// After a peer's heavier branch fails validation, how long we leave it
/// alone. A node still on the old rules after a network upgrade would
/// otherwise be downloaded and refused again every 15 seconds.
const INVALID_BRANCH_BACKOFF_SECS: u64 = 600;
const INVALID_BRANCH_MAX_PEERS: usize = 4_096;

/// Keys of `map` whose timestamp is younger than `ttl`, sorted.
fn fresh_entries(map: &HashMap<String, u64>, now: u64, ttl: u64) -> Vec<String> {
    let mut fresh: Vec<String> = map
        .iter()
        .filter(|(_, at)| now.saturating_sub(**at) < ttl)
        .map(|(key, _)| key.clone())
        .collect();
    fresh.sort();
    fresh
}

/// Drop census entries that are neither live nor seen within the TTL, then
/// count what is left by agent string.
fn retain_recent_agents(
    agents: &mut HashMap<String, String>,
    seen: &mut HashMap<String, u64>,
    live: &HashSet<String>,
    now: u64,
) -> BTreeMap<String, usize> {
    agents.retain(|addr, _| {
        live.contains(addr)
            || seen
                .get(addr)
                .is_some_and(|at| now.saturating_sub(*at) < PEER_AGENT_TTL_SECS)
    });
    seen.retain(|addr, _| agents.contains_key(addr));
    let mut versions = BTreeMap::new();
    for agent in agents.values() {
        *versions.entry(agent.clone()).or_insert(0) += 1;
    }
    versions
}

/// Whether `addr` may be dialled back now, recording the attempt if so.
fn claim_probe_slot(
    reachable: &HashMap<String, u64>,
    probed: &mut HashMap<String, u64>,
    addr: &str,
    now: u64,
) -> bool {
    if reachable
        .get(addr)
        .is_some_and(|at| now.saturating_sub(*at) < REACHABLE_TTL_SECS / 2)
    {
        return false;
    }
    if probed
        .get(addr)
        .is_some_and(|at| now.saturating_sub(*at) < PROBE_RETRY_SECS)
    {
        return false;
    }
    if probed.len() >= MAX_PROBED {
        probed.retain(|_, at| now.saturating_sub(*at) < PROBE_RETRY_SECS);
        if probed.len() >= MAX_PROBED {
            return false;
        }
    }
    probed.insert(addr.to_string(), now);
    true
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn one_peer_cannot_buy_unbounded_verification() {
        let mut budget = TxBudget::new();
        // A full 512-output transaction passes from a fresh peer…
        assert!(budget.take(512 + 64 + 1));
        // …but a stream of them runs dry within a burst.
        let mut taken = 0;
        while budget.take(577) {
            taken += 1;
            assert!(taken < 100, "budget never ran out");
        }
        assert!(taken < 10, "a burst allows {taken} more");
    }

    #[test]
    fn inbound_seats_per_address_are_few() {
        const { assert!(MAX_INBOUND_PER_IP >= 2) };
        const { assert!(MAX_INBOUND_PER_IP * 8 <= MAX_PEERS) };
    }
}

#[cfg(test)]
mod directory_ttl_tests {
    use super::*;

    #[test]
    fn the_census_keeps_live_and_recent_peers_only() {
        let now = 1_000_000;
        let mut agents: HashMap<String, String> = HashMap::new();
        let mut seen: HashMap<String, u64> = HashMap::new();
        for (addr, agent, at) in [
            ("1.1.1.1:17891", "nightfalld/1.1.4", now - 60),
            (
                "2.2.2.2:17891",
                "nightfalld/0.8.0",
                now - PEER_AGENT_TTL_SECS - 1,
            ),
            (
                "3.3.3.3:17891",
                "nightfalld/1.1.2",
                now - 10 * PEER_AGENT_TTL_SECS,
            ),
        ] {
            agents.insert(addr.into(), agent.into());
            seen.insert(addr.into(), at);
        }
        // A peer still connected never expires, however old its stamp.
        let live: HashSet<String> = ["3.3.3.3:17891".to_string()].into();
        let versions = retain_recent_agents(&mut agents, &mut seen, &live, now);
        assert_eq!(versions.get("nightfalld/1.1.4"), Some(&1));
        assert_eq!(versions.get("nightfalld/1.1.2"), Some(&1));
        assert_eq!(versions.get("nightfalld/0.8.0"), None);
        assert_eq!(agents.len(), 2);
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn only_recently_confirmed_addresses_are_published() {
        let now = 5_000_000;
        let map: HashMap<String, u64> = [
            ("a:1".to_string(), now - 10),
            ("b:1".to_string(), now - REACHABLE_TTL_SECS),
            ("c:1".to_string(), now - REACHABLE_TTL_SECS + 1),
        ]
        .into();
        assert_eq!(
            fresh_entries(&map, now, REACHABLE_TTL_SECS),
            vec!["a:1", "c:1"]
        );
    }

    #[test]
    fn dial_back_is_rate_limited_and_skips_known_reachable_nodes() {
        let now = 9_000_000;
        let mut reachable: HashMap<String, u64> = HashMap::new();
        let mut probed: HashMap<String, u64> = HashMap::new();
        assert!(claim_probe_slot(&reachable, &mut probed, "x:1", now));
        // Not again until the retry interval has passed.
        assert!(!claim_probe_slot(&reachable, &mut probed, "x:1", now + 60));
        assert!(claim_probe_slot(
            &reachable,
            &mut probed,
            "x:1",
            now + PROBE_RETRY_SECS
        ));
        // A node confirmed recently is not probed at all.
        reachable.insert("y:1".into(), now);
        assert!(!claim_probe_slot(&reachable, &mut probed, "y:1", now + 60));
        // ...until half its directory lifetime has passed.
        assert!(claim_probe_slot(
            &reachable,
            &mut probed,
            "y:1",
            now + REACHABLE_TTL_SECS / 2
        ));
    }

    #[test]
    fn the_probe_table_is_bounded() {
        let now = 1_000;
        let reachable: HashMap<String, u64> = HashMap::new();
        let mut probed: HashMap<String, u64> = HashMap::new();
        for i in 0..MAX_PROBED {
            assert!(claim_probe_slot(
                &reachable,
                &mut probed,
                &format!("n{i}:1"),
                now
            ));
        }
        assert!(!claim_probe_slot(
            &reachable,
            &mut probed,
            "late:1",
            now + 1
        ));
        assert_eq!(probed.len(), MAX_PROBED);
        // Once old entries age out, room is made again.
        assert!(claim_probe_slot(
            &reachable,
            &mut probed,
            "late:1",
            now + PROBE_RETRY_SECS
        ));
    }
}

/// How long a peer counts in the version census after it was last connected.
const PEER_AGENT_TTL_SECS: u64 = 30 * 60;
/// How long a dialled-back address stays in the published directory.
const REACHABLE_TTL_SECS: u64 = 24 * 60 * 60;
/// How long before a peer that did not answer a dial-back is tried again.
const PROBE_RETRY_SECS: u64 = 6 * 60 * 60;
const MAX_REACHABLE: usize = 1_024;
const MAX_PROBED: usize = 4_096;
const REORG_FETCH_MAX_PEERS: usize = 256;

/// Claim the side-channel reorg-fetch slot for one peer.
///
/// The throttle is deliberately peer-scoped. A broken or slow peer must not
/// suppress an independent peer that may have the heavier valid branch.
///
/// Expired entries are discarded so arbitrary peer addresses cannot make this
/// map grow without bound.
fn claim_reorg_fetch_slot(last_by_peer: &mut HashMap<String, u64>, addr: &str, now: u64) -> bool {
    last_by_peer.retain(|_, last| now.saturating_sub(*last) < REORG_FETCH_COOLDOWN_SECS);

    if last_by_peer.contains_key(addr) {
        return false;
    }

    // Keep peer-scoped recovery from becoming an unbounded peer-churn map.
    // If the cooldown window is saturated, fail closed for this peer and
    // try again after entries naturally expire.
    if last_by_peer.len() >= REORG_FETCH_MAX_PEERS {
        return false;
    }

    last_by_peer.insert(addr.to_string(), now);
    true
}

/// Pull a peer's chain on a fresh socket and weigh it. Used when live
/// `GetBlocks` cannot extend our tip — we are on a fork, not merely late.
fn kick_reorg_fetch(
    state: &SharedState,
    sess: &SessionHandle,
    shutdown: &Arc<Shutdown>,
    workers: &Arc<Workers>,
) {
    if shutdown.is_requested() {
        return;
    }
    if !sess.outbound {
        return;
    }
    let addr = sess
        .key
        .strip_prefix("out:")
        .unwrap_or(&sess.key)
        .to_string();
    if addr.starts_with("in:") {
        return;
    }
    let now = now_unix();
    {
        let Ok(mut g) = state.lock() else { return };
        g.invalid_branch_until.retain(|_, until| *until > now);
        if g.invalid_branch_until.contains_key(&addr) {
            return;
        }
        if !claim_reorg_fetch_slot(&mut g.last_reorg_fetch, &addr, now) {
            return;
        }
    }
    if shutdown.is_requested() {
        return;
    }

    tracing::info!("peer {addr} is ahead on a fork — fetching their chain");
    let st = Arc::clone(state);
    let stop = Arc::clone(shutdown);
    let workers = Arc::clone(workers);

    workers.spawn(move || {
        if stop.is_requested() {
            return;
        }

        if let Err(e) = sync_from_peer(&st, &addr, &stop) {
            if !stop.is_requested() {
                tracing::debug!("reorg fetch {addr}: {e}");
            }
        }
    });
}

fn spawn_status_ticker(state: SharedState, shutdown: Arc<Shutdown>, workers: Arc<Workers>) {
    workers.spawn(move || {
        if shutdown.wait_timeout(Duration::from_millis(400)) {
            return;
        }

        loop {
            if shutdown.is_requested() {
                break;
            }
            let sessions = {
                let Ok(g) = state.lock() else {
                    if shutdown.wait_timeout(STATUS_TICK) {
                        break;
                    }
                    continue;
                };
                g.sessions.all()
            };
            for s in sessions {
                if let Err(e) = s.send(&PeerMsg::GetStatus) {
                    tracing::debug!("status tick {}: {e}", s.key);
                }
            }
            if shutdown.wait_timeout(STATUS_TICK) {
                break;
            }
        }
    });
}

/// Seeds plus reachable listeners, filtered for the public directory.
pub fn merge_directory_peers(
    seeds: impl IntoIterator<Item = String>,
    reachable: impl IntoIterator<Item = String>,
    cap: usize,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for addr in seeds.into_iter().chain(reachable) {
        if !is_directory_addr(&addr) {
            continue;
        }
        if !seen.insert(addr.clone()) {
            continue;
        }
        out.push(addr);
        if out.len() >= cap {
            break;
        }
    }
    out
}

fn spawn_p2p_plane(
    state: SharedState,
    listen: String,
    mine: bool,
    shutdown: Arc<Shutdown>,
    workers: Arc<Workers>,
) {
    {
        let st = Arc::clone(&state);
        let stop = Arc::clone(&shutdown);
        let workers = Arc::clone(&workers);
        let child_workers = Arc::clone(&workers);
        workers.spawn(move || p2p_listen_loop(listen, st, stop, child_workers));
    }
    spawn_outbound_supervisor(
        Arc::clone(&state),
        Arc::clone(&shutdown),
        Arc::clone(&workers),
    );
    spawn_status_ticker(
        Arc::clone(&state),
        Arc::clone(&shutdown),
        Arc::clone(&workers),
    );
    spawn_dandelion_fluff(
        Arc::clone(&state),
        Arc::clone(&shutdown),
        Arc::clone(&workers),
    );
    if mine {
        let st = Arc::clone(&state);
        let stop = Arc::clone(&shutdown);
        let workers = Arc::clone(&workers);
        workers.spawn(move || mining_loop(st, stop));
    }
}

fn spawn_directory_bootstrap(
    state: SharedState,
    network: NetworkId,
    configured: Option<String>,
    genesis_hex: String,
    shutdown: Arc<Shutdown>,
    workers: Arc<Workers>,
) {
    // The directory uses direct HTTPS, not P2P SOCKS5.
    // Lockdown must never contact it directly.
    if nightfall_p2p::privacy_lockdown_enabled() {
        tracing::warn!("privacy lockdown: direct HTTPS peer directory disabled");
        return;
    }

    let url = match configured.as_deref().map(str::trim) {
        Some("off") | Some("none") | Some("false") => return,
        Some(s) if !s.is_empty() => s.to_string(),
        _ if network == NetworkId::Mainnet => DEFAULT_PEERS_DIRECTORY.to_string(),
        _ => return,
    };
    workers.spawn(move || {
        if shutdown.is_requested() {
            return;
        }

        match fetch_directory_peers(&url, &genesis_hex) {
            Ok(peers) if !peers.is_empty() => {
                if shutdown.is_requested() {
                    return;
                }

                if let Ok(mut g) = state.lock() {
                    if shutdown.is_requested() {
                        return;
                    }

                    let mut added = 0usize;
                    for addr in peers {
                        if !looks_like_dial_target(&addr) || !is_directory_addr(&addr) {
                            continue;
                        }
                        if g.suppressed_peers.contains(&addr) {
                            continue;
                        }
                        if g.peer_addrs.insert(addr.clone()) {
                            g.bootstrap.push(addr);
                            added += 1;
                        }
                    }

                    if added > 0 {
                        tracing::info!("directory {url}: {added} listening node(s) to dial");
                    }
                }
            }
            Ok(_) => tracing::debug!("directory {url}: empty"),
            Err(e) => {
                if !shutdown.is_requested() {
                    tracing::info!("directory {url}: {e}");
                }
            }
        }
    });
}

fn fetch_directory_peers(url: &str, genesis_hex: &str) -> anyhow::Result<Vec<String>> {
    let body: serde_json::Value = ureq::get(url)
        .timeout(Duration::from_secs(8))
        .call()
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .into_json()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(got) = body.get("genesis").and_then(|v| v.as_str()) {
        if !got.is_empty() && !genesis_hex.is_empty() && !genesis_hex.eq_ignore_ascii_case(got) {
            anyhow::bail!("directory genesis {got} does not match ours");
        }
    }
    let list = body
        .get("peers")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(list
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .filter(|a| is_directory_addr(a))
        .take(MAX_PEERS_PER_MSG)
        .collect())
}

/// Whether a peer's advertised tip includes `next_height`.
///
/// Peer heights come from the network and may be `u64::MAX`. Expressing
/// this as `peer_height + 1 > next_height` can overflow; the equivalent
/// comparison below cannot.
fn peer_covers_height(peer_height: u64, next_height: u64) -> bool {
    peer_height >= next_height
}

#[cfg(test)]
mod peer_height_wire_tests {
    use super::peer_covers_height;

    #[test]
    fn untrusted_max_height_cannot_overflow() {
        assert!(peer_covers_height(u64::MAX, u64::MAX));
        assert!(peer_covers_height(100, 100));
        assert!(!peer_covers_height(99, 100));
    }
}

fn finish_introduction(
    state: &SharedState,
    sess: &SessionHandle,
    peer_height: u64,
    started: std::time::Instant,
    label: &str,
) -> bool {
    let our = state
        .lock()
        .ok()
        .and_then(|g| g.chain.tip_height().map(|h| h.0))
        .unwrap_or(0);
    if peer_height.saturating_add(IBD_BEHIND) < our {
        return false;
    }
    if started.elapsed() < Duration::from_secs(INTRO_GRACE_SECS) {
        return false;
    }
    if let Ok(g) = state.lock() {
        let _ = sess.send(&PeerMsg::Peers {
            addrs: g.publishable_peers(),
        });
    }
    tracing::info!("introduced {label} — hanging up, they have the tip");
    true
}

/// One live session we might disconnect to free a seat.
#[derive(Debug, Clone)]
pub struct EvictionCandidate {
    pub key: String,
    pub height: Option<u64>,
    pub outbound: bool,
}

/// Pick a session that already has the chain. A seed's job is to introduce
/// newcomers, not to hold 128 miners who finished IBD an hour ago.
///
/// Returns `None` when every inbound is still catching up — stealing their
/// seat would recreate the "stuck at genesis" bug for someone else.
pub fn pick_eviction_victim(
    candidates: &[EvictionCandidate],
    our_tip: u64,
    protect: &str,
) -> Option<String> {
    let mut synced: Vec<&EvictionCandidate> = candidates
        .iter()
        .filter(|c| !c.outbound && c.key != protect)
        .filter(|c| match c.height {
            Some(h) => h.saturating_add(IBD_BEHIND) >= our_tip,
            None => true,
        })
        .collect();
    if synced.is_empty() {
        return None;
    }
    synced.sort_by_key(|c| std::cmp::Reverse(c.height.unwrap_or(u64::MAX)));
    Some(synced[0].key.clone())
}

fn evict_synced_inbound(state: &SharedState, protect: &str) -> bool {
    let (our_tip, candidates) = {
        let Ok(g) = state.lock() else {
            return false;
        };
        let tip = g.chain.tip_height().map(|h| h.0).unwrap_or(0);
        let list: Vec<EvictionCandidate> = g
            .sessions
            .all()
            .into_iter()
            .map(|s| EvictionCandidate {
                height: g.session_height.get(&s.key).copied(),
                key: s.key,
                outbound: s.outbound,
            })
            .collect();
        (tip, list)
    };
    let Some(key) = pick_eviction_victim(&candidates, our_tip, protect) else {
        return false;
    };
    let Some(sess) = state.lock().ok().and_then(|g| g.sessions.get(&key)) else {
        return false;
    };
    tracing::info!("evicted {key} (caught up) to make room for a new inbound");
    sess.disconnect();
    true
}

// -------------------------------------------------------------------- p2p ---

/// Inbound sessions one source address may hold at once. Generous for a few
/// nodes behind one NAT; far below the 128 seats one host could take before.
const MAX_INBOUND_PER_IP: usize = 4;

fn p2p_listen_loop(
    addr: String,
    state: SharedState,
    shutdown: Arc<Shutdown>,
    workers: Arc<Workers>,
) {
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("p2p bind {addr}: {e}");
            return;
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        tracing::error!("p2p listener nonblocking {addr}: {e}");
        return;
    }
    tracing::info!("p2p listening on {addr}");

    let pending = Arc::new(AtomicUsize::new(0));
    // Open inbound connections per source address (NF-2026-005). Without this
    // one host could hold every seat.
    let per_ip: Arc<Mutex<HashMap<std::net::IpAddr, usize>>> = Arc::new(Mutex::new(HashMap::new()));

    while !shutdown.is_requested() {
        match listener.accept() {
            Ok((stream, from)) => {
                if shutdown.is_requested() {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    break;
                }

                let live = state.lock().map(|g| g.sessions.len()).unwrap_or(MAX_PEERS);

                // Hard cap only. Soft cap is MAX_PEERS; overflow seats exist
                // so Hello can run and a synced miner can be asked to leave.
                if live >= MAX_PEERS.saturating_add(IBD_ACCEPT_BURST) {
                    tracing::debug!("session burst full, dropping connection");
                    continue;
                }

                let st = Arc::clone(&state);
                let stop = Arc::clone(&shutdown);
                let child_workers = Arc::clone(&workers);
                let peer_workers = Arc::clone(&child_workers);
                let peer = stream
                    .peer_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_default();

                // Bound active handlers before peer Hello.
                let limit = MAX_PEERS.saturating_add(IBD_ACCEPT_BURST);

                let admitted = pending.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < limit).then_some(n + 1)
                });

                if admitted.is_err() {
                    continue;
                }

                let ip = from.ip();
                let counted = !ip.is_loopback();
                if counted {
                    let mut open = per_ip.lock().unwrap();
                    let n = open.entry(ip).or_insert(0);
                    if *n >= MAX_INBOUND_PER_IP {
                        tracing::debug!(
                            "{ip}: {MAX_INBOUND_PER_IP} connections already open, dropping"
                        );
                        drop(open);
                        pending.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    *n += 1;
                }

                let seat = Arc::clone(&pending);
                let ip_seats = Arc::clone(&per_ip);

                child_workers.spawn(move || {
                    struct Release(Arc<AtomicUsize>);

                    impl Drop for Release {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }

                    struct ReleaseIp(
                        Arc<Mutex<HashMap<std::net::IpAddr, usize>>>,
                        Option<std::net::IpAddr>,
                    );

                    impl Drop for ReleaseIp {
                        fn drop(&mut self) {
                            if let (Some(ip), Ok(mut open)) = (self.1, self.0.lock()) {
                                if let Some(n) = open.get_mut(&ip) {
                                    *n = n.saturating_sub(1);
                                    if *n == 0 {
                                        open.remove(&ip);
                                    }
                                }
                            }
                        }
                    }

                    let _seat = Release(seat);
                    let _ip_seat = ReleaseIp(ip_seats, counted.then_some(ip));

                    if stop.is_requested() {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }

                    if let Err(e) = handle_peer(stream, st, peer.clone(), stop, peer_workers) {
                        tracing::debug!("peer {peer}: {e}");
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if shutdown.wait_timeout(Duration::from_millis(100)) {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!("p2p accept: {e}");
                if shutdown.wait_timeout(Duration::from_millis(100)) {
                    break;
                }
            }
        }
    }
}

fn handle_peer(
    stream: TcpStream,
    state: SharedState,
    peer_label: String,
    shutdown: Arc<Shutdown>,
    workers: Arc<Workers>,
) -> anyhow::Result<()> {
    if shutdown.is_requested() {
        return Ok(());
    }

    let pending_socket = shutdown.track_socket(&stream)?;

    prepare_live_socket(&stream)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut hello_writer = stream.try_clone()?;

    let (network, genesis) = {
        let g = state.lock().unwrap();
        (g.network, g.chain.genesis_hash)
    };

    let (session_key, peer_height, peer_addr, peer_compact) = match read_msg(&mut reader)? {
        PeerMsg::Hello {
            wire,
            network: net,
            genesis: g,
            listen_port,
            height: peer_height,
            agent,
            compact,
            ..
        } => {
            // Inbound never checked this, only outbound did — so the wire
            // version was a suggestion rather than a gate. An old node simply
            // dialled us instead of being dialled, and was served normally.
            // Refusing on one side only is not refusing.
            if wire != nightfall_types::WIRE_VERSION {
                tracing::info!(
                    "refused {peer_label} running {agent}: wire v{wire}, we need \
                     v{}",
                    nightfall_types::WIRE_VERSION
                );
                if let Some(addr) = dialable_addr(&peer_label, listen_port) {
                    if let Ok(mut st) = state.lock() {
                        st.forget_incompatible(&addr);
                    }
                }
                write_msg(
                    &mut hello_writer,
                    &PeerMsg::Error {
                        message: format!(
                            "wire version mismatch — you speak v{wire}, this network \
                             speaks v{}. Update from https://nightfallcoin.org; \
                             your coins are unaffected.",
                            nightfall_types::WIRE_VERSION
                        ),
                    },
                )?;
                return Ok(());
            }
            if net != network {
                write_msg(
                    &mut hello_writer,
                    &PeerMsg::Error {
                        message: "network mismatch".into(),
                    },
                )?;
                return Ok(());
            }
            if g != genesis.to_hex() {
                // Drop them rather than keeping the address around to dial
                // again every round. After a reset the old network is still
                // out there, still listening, and still costing a socket
                // timeout per attempt for a handshake that cannot succeed.
                if let Some(addr) = dialable_addr(&peer_label, listen_port) {
                    if let Ok(mut st) = state.lock() {
                        st.forget_incompatible(&addr);
                    }
                }
                write_msg(
                    &mut hello_writer,
                    &PeerMsg::Error {
                        message: "genesis mismatch".into(),
                    },
                )?;
                return Ok(());
            }
            // Learn the dialable identity before accepting the session.
            // The inbound socket itself is keyed by the observed ephemeral
            // source port, so suppression must use the advertised listen
            // address instead.
            let peer_addr = dialable_addr(&peer_label, listen_port);

            if let Some(addr) = peer_addr.as_ref() {
                let suppressed = state
                    .lock()
                    .map(|g| g.suppressed_peers.contains(addr))
                    .unwrap_or(true);

                if suppressed {
                    tracing::info!("refused removed peer {addr}");
                    write_msg(
                        &mut hello_writer,
                        &PeerMsg::Error {
                            message: "peer disabled".into(),
                        },
                    )?;
                    return Ok(());
                }

                let mut g = state.lock().unwrap();
                if g.peer_addrs.len() < MAX_PEERS {
                    g.mark_confirmed(addr.clone());
                    tracing::info!("learned peer address {addr} running {agent}");
                }
                let now = now_unix();
                if g.peer_agents.len() >= MAX_PEERS * 2 {
                    g.recent_peer_versions(now);
                }
                if g.peer_agents.len() < MAX_PEERS * 2 {
                    g.peer_agents.insert(addr.clone(), agent.clone());
                    g.peer_agent_seen.insert(addr.clone(), now);
                }
                if g.claim_probe(addr, now) {
                    let (st, sd, target) =
                        (Arc::clone(&state), Arc::clone(&shutdown), addr.clone());
                    workers.spawn(move || probe_listen_addr(&st, &target, &sd));
                }
            }

            // Always key inbound sockets by the observed connection, never
            // by the advertised listen address. See `outbound_key`.
            let session_key = inbound_key(&peer_label);
            note_peer_height(&state, peer_height);
            if let Ok(mut g) = state.lock() {
                g.session_height.insert(session_key.clone(), peer_height);
            }

            let (height, tip, our_port, our_pruned, our_first) = {
                let g = state.lock().unwrap();
                (
                    g.chain.tip_height().map(|h| h.0).unwrap_or(0),
                    g.chain.tip_hash().to_hex(),
                    g.listen_port,
                    g.chain.is_pruned(),
                    g.chain.first_height,
                )
            };
            write_msg(
                &mut hello_writer,
                &PeerMsg::HelloOk {
                    wire: nightfall_types::WIRE_VERSION,
                    network,
                    genesis: genesis.to_hex(),
                    height,
                    tip,
                    listen_port: our_port,
                    pruned: our_pruned,
                    first_height: our_first,
                    compact: true,
                },
            )?;
            (session_key, peer_height, peer_addr, compact)
        }
        other => {
            write_msg(
                &mut hello_writer,
                &PeerMsg::Error {
                    message: format!("expected hello, got {other:?}"),
                },
            )?;
            return Ok(());
        }
    };

    // Introducer: the whole point of this connection was the address book.
    //
    // Handled before the session pool is touched, so an introduction costs no
    // seat, no eviction and no entry in `session_height` — it costs one write
    // and a close. That is the difference between a machine that can point
    // 128 installs at the network and one that can point at thousands.
    if state.lock().map(|g| g.introducer).unwrap_or(false) {
        let intro = {
            let g = state.lock().unwrap();
            g.publishable_peers()
        };
        let n = intro.len();
        let _ = write_msg(&mut hello_writer, &PeerMsg::Peers { addrs: intro });
        tracing::debug!("introduced {peer_label} to {n} peer(s), closing");
        return Ok(());
    }

    if shutdown.is_requested() {
        return Ok(());
    }

    if state
        .lock()
        .map(|g| g.sessions.len() >= MAX_PEERS)
        .unwrap_or(false)
    {
        evict_synced_inbound(&state, &session_key);
    }

    if shutdown.is_requested() {
        return Ok(());
    }

    let sess = {
        let mut g = state.lock().unwrap();

        // remove_peer may have raced with the handshake after HelloOk.
        // Never install a session for a peer that became suppressed.
        if let Some(addr) = peer_addr.as_ref() {
            if g.suppressed_peers.contains(addr) {
                tracing::info!("discarded inbound session from removed peer {addr}");
                g.session_height.remove(&session_key);
                return Ok(());
            }

            g.inbound_peer_addrs
                .insert(session_key.clone(), addr.clone());
        }

        g.sessions
            .insert(session_key.clone(), hello_writer, false, peer_compact)
    };

    drop(pending_socket);

    // First gift: who else answers. A new install that only knows the
    // seed must leave this socket with somewhere else to dial.
    let intro = {
        let g = state.lock().unwrap();
        g.publishable_peers()
    };
    let _ = sess.send(&PeerMsg::Peers { addrs: intro });
    let result = peer_io_loop(
        &mut reader,
        &sess,
        &state,
        &peer_label,
        peer_height,
        &shutdown,
        &workers,
    );
    if let Ok(mut g) = state.lock() {
        g.sessions.remove(&session_key);
        g.session_height.remove(&session_key);
        if let Some(addr) = g.inbound_peer_addrs.remove(&session_key) {
            // Connected until now: count it for another TTL from here.
            if g.peer_agents.contains_key(&addr) {
                g.peer_agent_seen.insert(addr, now_unix());
            }
        }
    }
    result
}

/// Dial back a peer that connected to us, to learn whether it accepts
/// connections itself.
///
/// Most nodes sit behind a router and cannot be reached; publishing their
/// address only sends new installs to dead ends. A node that answers a
/// handshake we started is reachable, and goes into the directory every
/// node hands out. One handshake, then the socket is closed: this is a
/// check, not a session.
fn probe_listen_addr(state: &SharedState, addr: &str, shutdown: &Arc<Shutdown>) {
    if shutdown.is_requested() {
        return;
    }
    let proxy = state.lock().ok().and_then(|g| g.proxy.clone());
    let Ok((mut stream, _)) = connect_peer_via(addr, 5_000, proxy.as_ref()) else {
        return;
    };
    let Ok(_tracked) = shutdown.track_socket(&stream) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(8)));
    let Ok((network, genesis, height, tip, port, pruned, first)) = state.lock().map(|g| {
        (
            g.network,
            g.chain.genesis_hash,
            g.chain.tip_height().map(|h| h.0).unwrap_or(0),
            g.chain.tip_hash(),
            g.listen_port,
            g.chain.is_pruned(),
            g.chain.first_height,
        )
    }) else {
        return;
    };
    if is_self_connection(&stream, port) {
        return;
    }
    if handshake(
        &mut stream,
        network,
        genesis,
        height,
        tip,
        port,
        pruned,
        first,
    )
    .is_ok()
    {
        if let Ok(mut g) = state.lock() {
            g.note_reachable(addr, now_unix());
            g.mark_confirmed(addr.to_string());
        }
        tracing::debug!("dial-back to {addr} answered: reachable");
    }
}

fn prepare_live_socket(stream: &TcpStream) -> std::io::Result<()> {
    // Normalize inherited socket mode on macOS.
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    // Long read timeout: the peer may be quiet between 15-second blocks.
    // Writes are short so a stuck announce cannot pin a session forever.
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    Ok(())
}

// ------------------------------------------------- transaction admission --
//
// Verifying a transaction means checking up to 512 range proofs and several
// hundred signatures — seconds of CPU on a small machine. Until 1.1.9 that ran
// while the node's one lock was held, so a single peer replaying one
// well-formed transaction with a made-up input could stall block
// application, mining and every RPC indefinitely (NF-2026-003).
//
// Now: the stateless checks run without the lock, their result is remembered
// by the transaction's full content (a replay costs a hash, not a proof
// check), each peer has a verification budget, and the lock is taken only for
// the cheap UTXO lookups. The order of the checks is unchanged, so a peer
// still learns nothing about which outputs exist.

/// Was the transaction new to this node, or already held?
pub(crate) enum Admission {
    /// New, and every signature checked without the lock. Finish with
    /// [`finish_admission`] under the lock.
    Fresh(VerifiedInputs),
    Known,
}

/// Input keys the signatures were verified against, read under the lock and
/// checked outside it.
pub(crate) struct VerifiedInputs {
    keys: Vec<[u8; 32]>,
    check_keys: bool,
}

/// The locked half of admission: the relay policy and the state, again,
/// against the tip that is current *now* — the tip may have moved, even
/// across the fork height, while the proofs were checked (audit U04). Input
/// signatures are not verified again; every input must still resolve to the
/// key they were verified against.
pub(crate) fn finish_admission(
    g: &NodeInner,
    tx: &Transaction,
    inputs: &VerifiedInputs,
) -> Result<(), String> {
    g.chain.relay_fee_ok(tx)?;
    g.chain
        .precheck_tx_state_verified(tx, &inputs.keys, inputs.check_keys)
        .map_err(|e| e.to_string())
}

/// Results of stateless verification, by content hash. Bounded; oldest out.
struct StatelessCache {
    results: HashMap<[u8; 32], bool>,
    order: std::collections::VecDeque<[u8; 32]>,
}

const STATELESS_CACHE_ENTRIES: usize = 8_192;

static STATELESS_CACHE: std::sync::OnceLock<Mutex<StatelessCache>> = std::sync::OnceLock::new();

fn stateless_cache() -> &'static Mutex<StatelessCache> {
    STATELESS_CACHE.get_or_init(|| {
        Mutex::new(StatelessCache {
            results: HashMap::new(),
            order: std::collections::VecDeque::new(),
        })
    })
}

/// Hash of everything in the transaction, proofs included. The txid does not
/// cover range proofs or signatures, so it cannot key a verification result.
fn tx_content_key(tx: &Transaction, ctx: &[u8], binding: bool) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let body = serde_json::to_vec(tx).ok()?;
    let mut h = Sha256::new();
    h.update(b"nightfall:stateless-verdict:v1");
    h.update((ctx.len() as u64).to_le_bytes());
    h.update(ctx);
    h.update([u8::from(binding)]);
    h.update(body);
    Some(h.finalize().into())
}

/// Stateless admission without the node lock. `Ok(Fresh)` means the proofs
/// and signatures hold and the caller should run the state checks under the
/// lock (`Chain::precheck_tx_state`).
pub(crate) fn admit_tx(state: &SharedState, tx: &Transaction) -> Result<Admission, String> {
    let (ctx, binding, known, policy) = {
        let g = state.lock().unwrap();
        let (ctx, binding) = g.chain.tx_stateless_params();
        (
            ctx,
            binding,
            g.mempool.txs.contains_key(&tx.txid().to_hex()),
            g.chain.relay_fee_ok(tx),
        )
    };
    // Cheapest check first, and before anything is acknowledged: a
    // transaction below the relay policy is not worth a single proof, and a
    // held one is no longer "accepted" once the policy refuses it.
    policy?;
    if known {
        return Ok(Admission::Known);
    }
    if tx.is_coinbase() {
        return Err("coinbase transactions are not relayed".into());
    }
    let key = tx_content_key(tx, ctx, binding).ok_or("transaction does not serialize")?;
    let cached = stateless_cache().lock().unwrap().results.get(&key).copied();
    match cached {
        Some(false) => return Err("transaction failed verification before".into()),
        Some(true) => {}
        None => {
            let verdict = tx.verify_stateless_rules(ctx, binding);
            {
                let mut cache = stateless_cache().lock().unwrap();
                if cache.results.insert(key, verdict.is_ok()).is_none() {
                    cache.order.push_back(key);
                    while cache.order.len() > STATELESS_CACHE_ENTRIES {
                        if let Some(old) = cache.order.pop_front() {
                            cache.results.remove(&old);
                        }
                    }
                }
            }
            verdict.map_err(|e| e.to_string())?;
        }
    }
    // Input signatures depend on the spent outputs' keys: read those under
    // the lock (a lookup), verify without it (audit R11).
    let (keys, check_keys) = {
        let g = state.lock().unwrap();
        g.chain.tx_input_keys(tx).map_err(|e| e.to_string())?
    };
    nightfall_ledger::verify_input_signatures(tx, &keys, check_keys).map_err(|e| e.to_string())?;
    Ok(Admission::Fresh(VerifiedInputs { keys, check_keys }))
}

/// RPC and phone API entry point: proofs and signatures outside the lock,
/// policy and state inside.
pub(crate) fn submit_tx_unlocked(state: &SharedState, tx: Transaction) -> Result<String, String> {
    match admit_tx(state, &tx)? {
        Admission::Known => Ok(tx.txid().to_hex()),
        Admission::Fresh(inputs) => {
            let mut g = state.lock().unwrap();
            finish_admission(&g, &tx, &inputs)?;
            g.submit_checked_tx(tx)
        }
    }
}

/// Whether a held transaction may stay after the tip changed.
///
/// Its proofs and signatures were verified at admission, and nothing they
/// depend on can change after the fork activations already behind us, so the
/// recheck is the state and the relay policy only — cheap, under the lock
/// (audit R11). The policy is part of it on purpose: when the next block
/// crosses the hardening height, entries the new floor refuses leave the
/// pool instead of being mined or relayed as if accepted (audit U04).
pub(crate) fn mempool_entry_still_ok(chain: &Chain, tx: &Transaction) -> bool {
    chain.relay_fee_ok(tx).is_ok() && chain.precheck_tx_state(tx).is_ok()
}

/// A generous estimate of a block's JSON size on the wire: byte arrays are
/// written as decimal numbers, about 3.4 characters per byte.
pub(crate) fn approx_wire_bytes(block: &Block) -> usize {
    let b = &block.body;
    2_048 + b.outputs.len() * 3_400 + b.inputs.len() * 700 + b.kernels.len() * 900
}

/// Blocks with invalid proof of work a peer may push before it is dropped.
const MAX_BAD_BLOCKS_PER_PEER: u32 = 8;

enum PushedPow {
    /// Hashed without the lock and valid; pass on to `apply_block_prechecked`.
    Checked(Option<PowVerdict>),
    /// Hashed without the lock and invalid.
    Invalid,
    /// Not a candidate for our tip, or a branch: leave it to the normal paths.
    Unknown,
}

/// Hash a pushed block's proof of work outside the node lock — but only if it
/// would otherwise reach the hash: right height, our tip as parent, the
/// expected difficulty. Anything else is refused by cheap checks first.
fn pushed_block_pow(state: &SharedState, block: &Block) -> PushedPow {
    let params = {
        let g = match state.lock() {
            Ok(g) => g,
            Err(_) => return PushedPow::Unknown,
        };
        let extends_tip = block.header.height == g.chain.next_height()
            && block.header.prev_hash == g.chain.tip_hash()
            && block.header.difficulty == g.chain.next_difficulty();
        if !extends_tip {
            return PushedPow::Unknown;
        }
        g.chain.pow_params()
    };
    let verdict = PowVerdict::compute(block, params);
    if verdict.is_valid() {
        PushedPow::Checked(Some(verdict))
    } else {
        PushedPow::Invalid
    }
}

/// Whether a block that did not extend our tip is worth a proof-of-work hash.
#[derive(Debug, PartialEq, Eq)]
enum BranchCandidate {
    /// Its parent is a recent block of ours or already in the branch buffer.
    Yes,
    /// Parent unknown: not a branch we can use. Dropped, not counted — an
    /// honest peer on another fork sends these too.
    Orphan,
    /// Cannot be valid under any parent (difficulty zero). Counts against
    /// the peer.
    Malformed,
}

/// Cheap checks under the lock, no hashing of proof of work.
fn branch_candidate(g: &NodeInner, block: &Block) -> BranchCandidate {
    branch_candidate_in(&g.chain, &g.branch, block)
}

fn branch_candidate_in(
    chain: &Chain,
    branch: &HashMap<[u8; 32], Block>,
    block: &Block,
) -> BranchCandidate {
    if block.header.difficulty == 0 || block.header.height.0 == 0 {
        return BranchCandidate::Malformed;
    }
    let parent = block.header.prev_hash;
    let parent_height = block.header.height.0 - 1;
    let tip = chain.tip_height().map(|h| h.0).unwrap_or(0);
    let window = nightfall_consensus::MAX_REORG_DEPTH as u64 + 1;
    if parent_height <= tip && tip - parent_height < window && parent_height >= chain.first_height {
        let idx = (parent_height - chain.first_height) as usize;
        if chain.blocks.get(idx).is_some_and(|b| b.hash() == parent) {
            return BranchCandidate::Yes;
        }
    }
    if branch.values().any(|b| b.hash() == parent) {
        return BranchCandidate::Yes;
    }
    BranchCandidate::Orphan
}

/// Branch blocks a peer may make this node hash: a burst for a real fork,
/// then one every five seconds. Honest branch blocks arrive at block pace.
struct PowBudget {
    tokens: f64,
    last: Instant,
}

impl PowBudget {
    const BURST: f64 = 32.0;
    const PER_SECOND: f64 = 0.2;

    fn new() -> Self {
        Self {
            tokens: Self::BURST,
            last: Instant::now(),
        }
    }

    fn take(&mut self, cost: u64) -> bool {
        let now = Instant::now();
        let refill = now.duration_since(self.last).as_secs_f64() * Self::PER_SECOND;
        self.tokens = (self.tokens + refill).min(Self::BURST);
        self.last = now;
        if self.tokens >= cost as f64 {
            self.tokens -= cost as f64;
            true
        } else {
            false
        }
    }
}

/// Verification work a transaction costs, in proof-sized units.
fn tx_cost(tx: &Transaction) -> u64 {
    (tx.inputs.len() + tx.outputs.len() + tx.kernels.len()).max(1) as u64
}

/// Per-peer token bucket for verification work. Generous for honest relay —
/// a full 512-output transaction fits in a burst — and a hard ceiling on what
/// one connection can make this node verify per second.
struct TxBudget {
    tokens: f64,
    last: Instant,
}

impl TxBudget {
    const BURST: f64 = 4_096.0;
    const PER_SECOND: f64 = 512.0;

    fn new() -> Self {
        Self {
            tokens: Self::BURST,
            last: Instant::now(),
        }
    }

    fn take(&mut self, cost: u64) -> bool {
        let now = Instant::now();
        let refill = now.duration_since(self.last).as_secs_f64() * Self::PER_SECOND;
        self.tokens = (self.tokens + refill).min(Self::BURST);
        self.last = now;
        if self.tokens >= cost as f64 {
            self.tokens -= cost as f64;
            true
        } else {
            false
        }
    }
}

fn peer_io_loop(
    reader: &mut BufReader<TcpStream>,
    sess: &SessionHandle,
    state: &SharedState,
    peer_label: &str,
    mut last_peer_height: u64,
    shutdown: &Arc<Shutdown>,
    workers: &Arc<Workers>,
) -> anyhow::Result<()> {
    let introduced_at = std::time::Instant::now();
    let mut tx_budget = TxBudget::new();
    let mut branch_pow_budget = PowBudget::new();
    let mut bad_blocks = 0u32;
    loop {
        if shutdown.is_requested() {
            return Ok(());
        }
        if !sess.outbound
            && finish_introduction(state, sess, last_peer_height, introduced_at, peer_label)
        {
            return Ok(());
        }
        let msg = match read_msg(reader) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                if shutdown.is_requested() {
                    return Ok(());
                }
                sess.send(&PeerMsg::Ping { nonce: now_unix() })?;
                continue;
            }
            // A peer that sends us garbage or an oversized frame is dropped,
            // not tolerated in a retry loop.
            Err(e) => return Err(e.into()),
        };

        match msg {
            PeerMsg::Ping { nonce } => sess.send(&PeerMsg::Pong { nonce })?,
            PeerMsg::Pong { .. } => {}

            PeerMsg::GetPeers => {
                let addrs: Vec<String> = {
                    let g = state.lock().unwrap();
                    g.publishable_peers()
                };
                sess.send(&PeerMsg::Peers { addrs })?;
            }

            PeerMsg::Peers { addrs } => {
                let mut g = state.lock().unwrap();
                for a in addrs.into_iter().take(MAX_PEERS_PER_MSG) {
                    // Only accept things that parse as a socket address, so a
                    // peer cannot feed us arbitrary strings to dial.
                    if a.parse::<std::net::SocketAddr>().is_ok()
                        && g.peer_addrs.len() < MAX_PEERS
                        && !g.suppressed_peers.contains(&a)
                    {
                        g.peer_addrs.insert(a);
                    }
                }
            }

            PeerMsg::GetBlocks { from_height, limit } => {
                let blocks = {
                    let g = state.lock().unwrap();
                    if from_height < g.chain.first_height {
                        Vec::new()
                    } else {
                        // Clone only about what one reply can carry. Cloning
                        // up to 128 full bodies under the lock and trimming
                        // afterwards let any peer make this node copy hundreds
                        // of megabytes per request.
                        let skip = (from_height - g.chain.first_height) as usize;
                        let mut bytes = 0usize;
                        let mut page = Vec::new();
                        for block in g
                            .chain
                            .blocks
                            .iter()
                            .skip(skip)
                            .take(limit.min(MAX_BLOCKS_PER_REQUEST))
                        {
                            bytes += approx_wire_bytes(block);
                            if !page.is_empty() && bytes > nightfall_types::MAX_MESSAGE_BYTES {
                                break;
                            }
                            page.push(block.clone());
                        }
                        page
                    }
                };
                // Count limits alone are insufficient: 128 legitimate
                // blocks may serialize beyond the receiver's wire-frame cap.
                // Send the largest prefix that is guaranteed to fit. Clients
                // paginate short byte-limited pages until the requested count
                // or actual chain end is reached.
                let blocks = nightfall_p2p::fit_blocks_response_mode(blocks, sess.compact)?;
                sess.send(&PeerMsg::Blocks { blocks })?;
            }

            PeerMsg::GetStatus => {
                let g = state.lock().unwrap();
                sess.send(&PeerMsg::Status {
                    height: g.chain.tip_height().map(|h| h.0).unwrap_or(0),
                    tip: g.chain.tip_hash().to_hex(),
                    bits: g.chain.next_difficulty() as u32,
                    peers: g.sessions.len(),
                    mempool: g.mempool.len(),
                })?;
            }

            PeerMsg::Status { height, tip, .. } => {
                last_peer_height = height;
                note_peer_height(state, height);
                let (want, our_tip) = {
                    let mut g = state.lock().unwrap();
                    g.session_height.insert(sess.key.clone(), height);
                    let next = next_needed_height(&g);
                    let our_tip = g.chain.tip_hash().to_hex();
                    let want = if peer_covers_height(height, next) {
                        Some(claim_ibd_from(&mut g))
                    } else {
                        None
                    };
                    (want, our_tip)
                };
                if let Some(from_height) = want {
                    // Distinct pages per peer. Starting at `tip − 1` used
                    // to include a block we already hold; apply_block then
                    // returned BadHeight and the rest of the page was
                    // thrown away.
                    sess.send(&PeerMsg::GetBlocks {
                        from_height,
                        limit: MAX_BLOCKS_PER_REQUEST,
                    })?;
                } else if tip != our_tip && sess.outbound {
                    kick_reorg_fetch(state, sess, shutdown, workers);
                }
            }

            PeerMsg::Block { block } => {
                let height = block.header.height.0;
                // Proof of work is a 32 MiB memory-hard hash. It is computed
                // here, without the node lock; until 1.1.9 it ran under the
                // lock, so a stream of blocks with the right height and parent
                // and a made-up nonce kept the whole node busy. A peer whose
                // blocks keep failing it is dropped.
                let pow = match pushed_block_pow(state, &block) {
                    PushedPow::Checked(verdict) => verdict,
                    PushedPow::Invalid => {
                        bad_blocks += 1;
                        tracing::debug!("{peer_label}: block {height} has invalid proof of work");
                        if bad_blocks >= MAX_BAD_BLOCKS_PER_PEER {
                            return Err(anyhow::anyhow!(
                                "peer keeps sending blocks with invalid proof of work"
                            ));
                        }
                        continue;
                    }
                    PushedPow::Unknown => None,
                };
                let applied = {
                    let mut g = state.lock().unwrap();
                    match g
                        .chain
                        .apply_block_prechecked(block.clone(), now_unix(), pow.as_ref())
                    {
                        Ok(()) => {
                            g.mempool.remove_included(&block);
                            g.mempool.expire(now_unix());
                            g.bump_tip();
                            let _ = g.persist();
                            g.branch.clear();
                            true
                        }
                        Err(e) => {
                            tracing::debug!("block {height} rejected: {e}");
                            false
                        }
                    }
                };
                if applied {
                    tracing::info!("accepted block {height} from {peer_label}");
                    let g = state.lock().unwrap();
                    g.announce_block(block);
                } else {
                    // It did not extend our tip. If its parent is a block we
                    // hold, this is a competing branch rather than junk, and
                    // refusing to look at it is how a fork becomes permanent.
                    // A branch block must at least carry valid work for the
                    // difficulty it claims; that hash is paid for here, without
                    // the lock, and counts against the peer when it fails.
                    //
                    // Everything cheap comes first (audit NF-H-02): a block
                    // whose parent is neither a recent block of ours nor one
                    // in the branch buffer is dropped without hashing — until
                    // 2.0.1 a made-up parent still bought a 32 MiB hash. A
                    // claimed difficulty of zero is malformed, not "easy".
                    // And branch hashing has its own per-peer budget.
                    if pow.is_none() {
                        let candidate = state
                            .lock()
                            .ok()
                            .map(|g| (branch_candidate(&g, &block), g.chain.pow_params()));
                        let Some((verdict, params)) = candidate else {
                            continue;
                        };
                        match verdict {
                            BranchCandidate::Orphan => continue,
                            BranchCandidate::Malformed => {
                                bad_blocks += 1;
                                if bad_blocks >= MAX_BAD_BLOCKS_PER_PEER {
                                    return Err(anyhow::anyhow!(
                                        "peer keeps sending malformed blocks"
                                    ));
                                }
                                continue;
                            }
                            BranchCandidate::Yes => {}
                        }
                        if !branch_pow_budget.take(1) {
                            tracing::debug!(
                                "{peer_label}: branch proof-of-work budget spent; block {height} ignored"
                            );
                            continue;
                        }
                        if !block.pow_is_valid(params) {
                            bad_blocks += 1;
                            if bad_blocks >= MAX_BAD_BLOCKS_PER_PEER {
                                return Err(anyhow::anyhow!(
                                    "peer keeps sending blocks with invalid proof of work"
                                ));
                            }
                            continue;
                        }
                    }
                    consider_branch(state, block, peer_label);
                }
            }

            PeerMsg::Tx { tx } => {
                // Proof work is paid for from this peer's budget, and runs
                // without the node lock; see `admit_tx`.
                if !tx_budget.take(tx_cost(&tx)) {
                    tracing::debug!(
                        "{peer_label}: transaction verification budget spent; tx ignored"
                    );
                    continue;
                }
                let newly = match admit_tx(state, &tx) {
                    Ok(Admission::Fresh(inputs)) => {
                        let mut g = state.lock().unwrap();
                        match finish_admission(&g, &tx, &inputs) {
                            Ok(()) => g.mempool.insert(tx.clone(), now_unix()),
                            Err(e) => {
                                tracing::debug!("reject tx: {e}");
                                false
                            }
                        }
                    }
                    Ok(Admission::Known) => false,
                    Err(e) => {
                        tracing::debug!("reject tx: {e}");
                        false
                    }
                };
                if newly {
                    propagate_tx(state, &tx, Some(sess.key.as_str()), false);
                }
            }

            PeerMsg::InvBlock { height, .. } => {
                last_peer_height = last_peer_height.max(height);
                note_peer_height(state, height);
                let want = {
                    let mut g = state.lock().unwrap();
                    if peer_covers_height(height, next_needed_height(&g)) {
                        Some(claim_ibd_from(&mut g))
                    } else {
                        None
                    }
                };
                if let Some(from_height) = want {
                    sess.send(&PeerMsg::GetBlocks {
                        from_height,
                        limit: MAX_BLOCKS_PER_REQUEST,
                    })?;
                }
            }

            PeerMsg::Blocks { blocks } => {
                if blocks.len() > MAX_BLOCKS_PER_REQUEST {
                    return Err(anyhow::anyhow!("peer sent an oversized block batch"));
                }
                let short_response = blocks.len() < MAX_BLOCKS_PER_REQUEST;
                let page = precheck_ibd_page(state, blocks);
                let outcome = {
                    let mut g = state.lock().unwrap();
                    let outcome = apply_ibd_page(&mut g, page, now_unix());
                    if let IbdPage::Applied(n) = outcome {
                        g.stalled_on_fork.store(false, Ordering::SeqCst);
                        g.bump_tip();
                        let _ = g.persist();
                        tracing::info!("extended +{n} from {peer_label}");
                    }
                    outcome
                };
                // Keep pulling. Parallel peers fetch different pages;
                // out-of-order ones sit in ibd_buffer until the hole fills.
                let (want, reject) = {
                    let mut g = state.lock().unwrap();
                    let next = next_needed_height(&g);
                    let behind = peer_covers_height(last_peer_height, next);
                    match outcome {
                        IbdPage::Applied(_) if behind && short_response => {
                            // P2P caps bytes as well as block count. Do not
                            // jump 128 heights when the peer delivered fewer.
                            let next = next_needed_height(&g);
                            tracing::debug!("short IBD response; request successor {next}");
                            (
                                Some(next_ibd_claim_after_short_page(next, &mut g.ibd_from)),
                                false,
                            )
                        }
                        IbdPage::Applied(_) | IbdPage::Buffered if behind => {
                            (Some(claim_ibd_from(&mut g)), false)
                        }
                        IbdPage::Rejected if behind => (None, true),
                        _ => (None, false),
                    }
                };
                if let Some(from_height) = want {
                    sess.send(&PeerMsg::GetBlocks {
                        from_height,
                        limit: MAX_BLOCKS_PER_REQUEST,
                    })?;
                } else if reject {
                    if let Ok(g) = state.lock() {
                        g.stalled_on_fork.store(true, Ordering::SeqCst);
                    }
                    kick_reorg_fetch(state, sess, shutdown, workers);
                }
            }

            _ => {}
        }
    }
}

/// Remember the best tip height a peer has claimed.
///
/// Only ever raised by a peer that is genuinely ahead, and stamped with the
/// time so it can expire. A peer could lie about being ahead — the cost of
/// believing one is that mining pauses, not that anything invalid is accepted,
/// and a node that pauses is strictly safer than one that forks.
fn note_peer_height(state: &SharedState, height: u64) {
    if let Ok(mut g) = state.lock() {
        let now = now_unix();
        // Expire a stale claim, so a peer that disappeared cannot stall mining
        // forever on a height nobody can serve any more.
        if now.saturating_sub(g.best_peer_seen) > PEER_HEIGHT_TTL_SECS {
            g.best_peer_height = 0;
        }
        let ours = g.chain.tip_height().map(|h| h.0).unwrap_or(0);
        let was_behind = g.best_peer_height > ours;
        if height > g.best_peer_height {
            g.best_peer_height = height;
        }
        if height >= g.best_peer_height {
            g.best_peer_seen = now;
        }
        // The catch-up clock starts when we first *learn* we are behind, not
        // when the process started. A slow first handshake would otherwise
        // burn the whole window before anyone had spoken.
        if g.best_peer_height > ours && !was_behind {
            g.behind_since = now;
        }
    }
}

/// How long a peer's claimed height stays believed without confirmation.
pub const PEER_HEIGHT_TTL_SECS: u64 = 120;

/// Weigh a block that forks from a chain we already hold.
///
/// The receiving side of a push cannot ask for anything: it has one block at a
/// time, arriving in order. So each rejected block whose parent we know is kept
/// by parent hash, the branch is walked forward as far as it goes, and the
/// result is offered to `maybe_reorg_to` — which applies the ordinary rule,
/// cumulative work, and verifies only the untrusted suffix. Nothing here
/// shortcuts a check on new blocks; it only gives the existing check
/// something to look at.
fn consider_branch(state: &SharedState, block: Block, peer_label: &str) {
    let mut g = match state.lock() {
        Ok(g) => g,
        Err(_) => return,
    };

    // Keep it first, then look for where the branch meets our chain.
    //
    // Only the first block of a branch has a parent we hold; every one after it
    // descends from a block that exists solely in this buffer. Requiring a
    // known parent before storing therefore discarded the entire branch after
    // its first block — the run could never grow past one, and never outweigh
    // anything.
    // Only the reorg window matters: a fork deeper than MAX_REORG_DEPTH is
    // refused below anyway. Until 1.1.9 this hashed every block header in the
    // chain — over 600,000 on a full node — under the node lock, for any
    // rejected block a peer pushed, however made-up its parent (NF-local).
    let window = nightfall_consensus::MAX_REORG_DEPTH + 1;
    let first = g.chain.blocks.len().saturating_sub(window);
    let recent: HashMap<[u8; 32], usize> = g.chain.blocks[first..]
        .iter()
        .enumerate()
        .map(|(i, b)| (b.hash().0, first + i))
        .collect();

    // A block is kept only if its parent is a recent block of ours or a block
    // already in the buffer. A made-up parent is not a branch.
    let parent = block.header.prev_hash.0;
    let parent_in_branch = g.branch.values().any(|b| b.hash().0 == parent);
    if !recent.contains_key(&parent) && !parent_in_branch {
        return;
    }
    if g.branch.len() >= MAX_BRANCH_BLOCKS {
        g.branch.clear();
    }
    g.branch.insert(parent, block);

    // The fork root is the highest recent block of ours that something in the
    // buffer claims as its parent.
    let Some(fork_at) = g.branch.keys().filter_map(|p| recent.get(p).copied()).max() else {
        return;
    };

    // Only the blocks we do not already have. Copying `blocks[..=fork_at]`
    // duplicated the whole archive on every one-block fork, which is what
    // pushed an 8 GB seed into the OOM killer.
    let ancestor_height = g.chain.blocks[fork_at].header.height.0;
    let mut suffix = Vec::new();
    let mut cursor = g.chain.blocks[fork_at].hash().0;
    while let Some(next) = g.branch.get(&cursor) {
        cursor = next.hash().0;
        suffix.push(next.clone());
        if suffix.len() > MAX_BRANCH_BLOCKS {
            break;
        }
    }
    if suffix.is_empty() {
        return;
    }

    let our_tip = g.chain.tip_height().map(|h| h.0).unwrap_or(0);
    let rewind = our_tip.saturating_sub(ancestor_height) as usize;
    if rewind > nightfall_consensus::MAX_REORG_DEPTH {
        g.stalled_on_fork.store(true, Ordering::SeqCst);
        g.fork_rewind.store(rewind as u64, Ordering::SeqCst);
        return;
    }
    let Some(rewind_work) = g.chain.rewound_work(rewind) else {
        tracing::debug!("branch from {peer_label} rewinds further than the undo window");
        return;
    };
    let suffix_work: u128 = suffix.iter().map(|block| block.work()).sum();
    if g.chain
        .total_work
        .saturating_sub(rewind_work)
        .saturating_add(suffix_work)
        <= g.chain.total_work
    {
        return;
    }

    let trial = match g.chain.prepare_suffix_trial(ancestor_height) {
        Ok(trial) => trial,
        Err(error) => {
            tracing::debug!("branch from {peer_label} not prepared: {error}");
            return;
        }
    };
    let before = g.chain.block_count();
    let guard = Arc::clone(&g.reorg_in_flight);
    drop(g);

    let Some(_flight) = ReorgFlight::begin(&guard) else {
        tracing::debug!("branch from {peer_label} skipped — a reorg is already being verified");
        return;
    };

    let verdict = Chain::finish_suffix(trial, suffix, now_unix());

    let Ok(g) = state.lock() else { return };
    let mut g = g;
    match verdict {
        Ok(Some(reorg)) => {
            if g.chain.splice_suffix(reorg) {
                g.stalled_on_fork.store(false, Ordering::SeqCst);
                g.fork_rewind.store(0, Ordering::SeqCst);
                // A reorg replaces the tip, and until 0.8.4 the
                // mempool was never told. Anything the new branch had already
                // mined stayed behind and then poisoned every block template
                // — which is how one node stopped mining for hours while its
                // log repeated "duplicate output commitment" once a second.
                let dropped = g
                    .mempool
                    .unacceptable_ids(|tx| mempool_entry_still_ok(&g.chain, tx));
                if !dropped.is_empty() {
                    let n = g.mempool.drop_ids(&dropped);
                    tracing::info!("reorg: dropped {n} mempool tx(s) the new branch invalidates");
                }
                let after = g.chain.block_count();
                tracing::info!(
                    "reorged onto a heavier branch from {peer_label}: {before} -> {after} blocks, \
                     work {}",
                    g.chain.total_work
                );
                g.branch.clear();
                g.bump_tip();
                let _ = g.persist();
            } else {
                tracing::debug!("branch from {peer_label} lost the race — our chain moved on");
            }
        }
        Ok(None) => {}
        Err(e) => tracing::debug!("branch from {peer_label} not adopted: {e}"),
    }
}

/// Marks a reorg verification as running, and clears the mark on any exit.
///
/// A plain `store(false)` at the end of the function is not enough: the paths
/// out of a reorg include several `?` returns and a panic would leave the flag
/// set forever, which would silently disable reorgs for the rest of the
/// process's life. Nothing would log; the node would simply stop reconciling.
struct ReorgFlight(Arc<AtomicBool>);

impl ReorgFlight {
    fn begin(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(Arc::clone(flag)))
    }
}

impl Drop for ReorgFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Search window for a reorg ancestor.
///
/// Reorg depth is the number of OUR blocks abandoned, not the peer's
/// distance from its own tip.  Therefore an ahead peer is searched
/// starting at our tip, while a shorter peer starts at its tip.
///
/// Returns `(highest_possible_common_height, how_far_back_to_search)`.
fn ancestor_search_window(our_height: u64, peer_height: u64) -> Option<(u64, u64)> {
    let start = our_height.min(peer_height);
    let already_rewound = our_height.saturating_sub(start);
    let max_rewind = nightfall_consensus::MAX_REORG_DEPTH as u64;

    if already_rewound > max_rewind {
        return None;
    }

    let remaining = max_rewind.saturating_sub(already_rewound);
    Some((start, remaining.min(start)))
}

/// Find the highest matching height in `[start - max_back, start]`.
///
/// `same_at(h)` returns whether both chains contain the same block at `h`.
/// Exponential probing finds a matching bracket quickly; binary refinement
/// then returns the actual highest common height rather than merely one
/// sampled height.
fn highest_common_within<F>(start: u64, max_back: u64, mut same_at: F) -> Option<u64>
where
    F: FnMut(u64) -> Option<bool>,
{
    if same_at(start)? {
        return Some(start);
    }

    let max_back = max_back.min(start);
    if max_back == 0 {
        return None;
    }

    // `upper_mismatch` is known to be on the divergent suffix.
    let mut upper_mismatch = start;
    let mut back = 1u64;

    loop {
        // Always probe the actual boundary, even when it is not a power of 2.
        let distance = back.min(max_back);
        let probe = start - distance;

        if same_at(probe)? {
            // We now have:
            //
            //     probe = known shared
            //     upper_mismatch = known divergent
            //
            // Refine to the highest shared block.
            let mut lo = probe;
            let mut hi = upper_mismatch;

            while lo.saturating_add(1) < hi {
                let mid = lo + (hi - lo) / 2;
                if same_at(mid)? {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }

            return Some(lo);
        }

        upper_mismatch = probe;

        if distance == max_back {
            return None;
        }

        back = back.saturating_mul(2);
    }
}

/// Highest height at which we and this peer hold the same block.
///
/// The search is bounded by the number of OUR blocks a reorg may abandon.
/// This matters for an ahead peer: it may be hundreds of blocks ahead while
/// differing from us only one block back.
fn common_ancestor(
    state: &SharedState,
    stream: &mut TcpStream,
    peer_h: u64,
    peer_tip: &str,
) -> Option<u64> {
    let (our_h, peer_tip_is_ours) = {
        let g = state.lock().ok()?;
        let our_h = g.chain.tip_height().map(|h| h.0)?;
        let peer_tip_is_ours = g
            .chain
            .hash_at(peer_h)
            .map(|hash| hash.to_hex() == peer_tip)
            .unwrap_or(false);
        (our_h, peer_tip_is_ours)
    };

    // Same-chain lag is not a reorg and is therefore not bounded by
    // MAX_REORG_DEPTH. This check must happen before the reorg window.
    if peer_tip_is_ours {
        return Some(peer_h);
    }

    let (start, max_back) = ancestor_search_window(our_h, peer_h)?;

    highest_common_within(start, max_back, |height| {
        let ours = {
            let g = state.lock().ok()?;
            g.chain.hash_at(height)?.to_hex()
        };

        let theirs = if height == peer_h {
            peer_tip.to_owned()
        } else {
            let batch = nightfall_p2p::request_blocks(stream, height, 1).ok()?;
            let block = batch.first()?;

            // Do not let a malformed peer answer a probe with another height.
            if block.header.height.0 != height {
                return None;
            }

            block.hash().to_hex()
        };

        Some(ours == theirs)
    })
}

#[cfg(test)]
mod common_ancestor_search_tests {
    use super::{ancestor_search_window, highest_common_within};

    #[test]
    fn finds_an_ancestor_that_is_not_an_exponential_probe() {
        let actual = 23;
        assert_eq!(
            highest_common_within(100, 100, |h| Some(h <= actual)),
            Some(actual)
        );
    }

    #[test]
    fn returns_the_highest_common_height() {
        let actual = 95;
        assert_eq!(
            highest_common_within(100, 100, |h| Some(h <= actual)),
            Some(actual)
        );
    }

    #[test]
    fn ahead_peer_is_searched_from_our_tip() {
        // Peer is 699 blocks ahead, but a one-block fork is still a
        // one-block rewind from our point of view.
        assert_eq!(ancestor_search_window(2_000, 2_699), Some((2_000, 500)));
    }

    #[test]
    fn shorter_divergent_peer_beyond_reorg_depth_has_no_window() {
        // Even its tip is already 600 of our blocks behind.
        assert_eq!(ancestor_search_window(1_000, 400), None);
    }

    // The boundary itself is valid; one block beyond it must be refused.
    #[test]
    fn exactly_at_reorg_depth_boundary_is_accepted() {
        let depth = nightfall_consensus::MAX_REORG_DEPTH as u64;
        let ours = depth + 100;
        let (start, max_back) = ancestor_search_window(ours, ours).unwrap();

        assert_eq!(start, ours);
        assert_eq!(max_back, depth);
        assert_eq!(
            highest_common_within(start, max_back, |h| Some(h <= ours - depth)),
            Some(ours - depth)
        );
        assert_eq!(
            highest_common_within(start, max_back, |h| Some(h < ours - depth)),
            None
        );
        assert_eq!(ancestor_search_window(ours, ours - depth - 1), None);
    }

    #[test]
    fn ancestor_below_the_reorg_window_is_not_returned() {
        assert_eq!(highest_common_within(1_000, 500, |h| Some(h <= 499)), None);
    }
}

/// How many blocks to push to a lagging peer in one sync round.
///
/// Bounded on purpose. Uploading an unlimited run of blocks to whoever asks is
/// bandwidth amplification, and the periodic sync task comes back shortly, so a
/// peer that is far behind catches up over several rounds rather than in one
/// burst that a stranger could trigger at will.
const PUSH_BATCH: usize = 256;

/// Send a lagging peer the blocks it is missing, over a connection we already
/// have open.
///
/// The receiving side applies each block through its normal inbound path, so
/// nothing here bypasses validation: every block is checked against its own
/// rules on arrival, and any that does not connect is simply rejected.
fn push_blocks_to(state: &SharedState, stream: &mut TcpStream, from_height: u64, addr: &str) {
    // `from_height` is the last height we and the peer agree on, so the first
    // block sent is the one immediately after it — the block they can attach.
    let mut from = from_height;
    let mut sent = 0usize;

    while sent < PUSH_BATCH {
        let batch = {
            let Ok(g) = state.lock() else { return };
            g.chain
                .blocks_from(from, (PUSH_BATCH - sent).min(MAX_BLOCKS_PER_REQUEST))
        };
        if batch.is_empty() {
            break;
        }
        let next = batch
            .last()
            .map(|b| b.header.height.0 + 1)
            .unwrap_or(from + 1);

        for block in batch {
            if broadcast_block(stream, &block).is_err() {
                // A peer that hangs up mid-push is not an error worth
                // shouting about; the next round picks up where this stopped.
                tracing::debug!("push to {addr} ended after {sent} block(s)");
                return;
            }
            sent += 1;
        }
        from = next;
    }

    if sent > 0 {
        tracing::info!("pushed {sent} block(s) to {addr}, which was behind");
    }
}

fn push_blocks_via_session(
    state: &SharedState,
    sess: &SessionHandle,
    from_height: u64,
    addr: &str,
) {
    let mut from = from_height;
    let mut sent = 0usize;
    while sent < PUSH_BATCH {
        let batch = {
            let Ok(g) = state.lock() else { return };
            g.chain
                .blocks_from(from, (PUSH_BATCH - sent).min(MAX_BLOCKS_PER_REQUEST))
        };
        if batch.is_empty() {
            break;
        }
        let next = batch
            .last()
            .map(|b| b.header.height.0 + 1)
            .unwrap_or(from + 1);
        for block in batch {
            if sess.send_block(&block).is_err() {
                tracing::debug!("push to {addr} ended after {sent} block(s)");
                return;
            }
            sent += 1;
        }
        from = next;
    }
    if sent > 0 {
        tracing::info!("pushed {sent} block(s) to {addr} on live session");
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShorterPeerAction {
    /// The peer's tip is one of our blocks. It is genuinely behind.
    PushFrom(u64),
    /// The peer diverges before its tip. Fetch and evaluate its suffix.
    EvaluateFrom(u64),
}

/// Height alone is not fork choice.
///
/// A lower-height peer is only known to be behind when its advertised
/// tip is also our block at that height. Otherwise it is a competing
/// branch and must be judged by validated cumulative work.
fn shorter_peer_action(peer_height: u64, common_ancestor: u64) -> ShorterPeerAction {
    debug_assert!(common_ancestor <= peer_height);

    if common_ancestor == peer_height {
        ShorterPeerAction::PushFrom(common_ancestor)
    } else {
        ShorterPeerAction::EvaluateFrom(common_ancestor.saturating_add(1))
    }
}

#[cfg(test)]
mod shorter_peer_fork_tests {
    use super::{shorter_peer_action, ShorterPeerAction};

    #[test]
    fn lower_peer_on_our_chain_is_really_behind() {
        assert_eq!(
            shorter_peer_action(100, 100),
            ShorterPeerAction::PushFrom(100)
        );
    }

    #[test]
    fn lower_peer_on_another_branch_is_evaluated() {
        assert_eq!(
            shorter_peer_action(100, 95),
            ShorterPeerAction::EvaluateFrom(96)
        );
    }
}

fn sync_from_peer(state: &SharedState, addr: &str, shutdown: &Arc<Shutdown>) -> anyhow::Result<()> {
    if shutdown.is_requested() {
        return Ok(());
    }

    let proxy = state.lock().ok().and_then(|g| g.proxy.clone());
    let (mut stream, used_tor) = connect_peer_via(addr, 15_000, proxy.as_ref())?;
    let _pending_socket = shutdown.track_socket(&stream)?;

    if shutdown.is_requested() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return Ok(());
    }
    // Connect is 15s. Pages of 128 blocks over Tor need the live-session
    // budget or a mid-chain fetch dies and looks like "sync is stuck".
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
    if shutdown.is_requested() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return Ok(());
    }

    if let Ok(g) = state.lock() {
        if shutdown.is_requested() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Ok(());
        }
        g.last_tor_ok.store(used_tor, Ordering::Relaxed);
    }
    let (network, genesis, our_h, tip, port, our_pruned, our_first) = {
        let g = state.lock().unwrap();
        (
            g.network,
            g.chain.genesis_hash,
            g.chain.tip_height().map(|h| h.0).unwrap_or(0),
            g.chain.tip_hash(),
            g.listen_port,
            g.chain.is_pruned(),
            g.chain.first_height,
        )
    };

    let intro = match handshake(
        &mut stream,
        network,
        genesis,
        our_h,
        tip,
        port,
        our_pruned,
        our_first,
    ) {
        Ok(v) => v,
        Err(e) => {
            // Inbound already dropped genesis-mismatch peers. Outbound did
            // not, so `peers.json` entries from an abandoned chain were
            // redialled forever — reachable, listening, and useless.
            if e.to_string().contains("genesis mismatch") {
                if let Ok(mut st) = state.lock() {
                    st.forget_incompatible(addr);
                }
            }
            return Err(e.into());
        }
    };
    let (peer_h, peer_tip) = (intro.height, intro.tip.clone());

    if shutdown.is_requested() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return Ok(());
    }

    {
        let mut g = state.lock().unwrap();
        if shutdown.is_requested() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Ok(());
        }
        g.mark_confirmed(addr.to_string());
        // Who can still answer for the whole chain, recorded the moment they
        // say so rather than discovered by an empty reply later.
        if intro.is_archive() {
            g.archive_peers.insert(addr.to_string());
        } else {
            g.archive_peers.remove(addr);
        }
    }
    if shutdown.is_requested() {
        return Ok(());
    }

    note_peer_height(state, peer_h);

    if shutdown.is_requested() {
        return Ok(());
    }

    // Learn about the rest of the network from this peer.
    if write_msg(&mut stream, &PeerMsg::GetPeers).is_ok() {
        let mut reader = std::io::BufReader::new(stream.try_clone()?);
        if let Ok(PeerMsg::Peers { addrs }) = read_msg(&mut reader) {
            let mut g = state.lock().unwrap();
            for a in addrs.into_iter().take(MAX_PEERS_PER_MSG) {
                if a.parse::<std::net::SocketAddr>().is_ok()
                    && g.peer_addrs.len() < MAX_PEERS
                    && !g.suppressed_peers.contains(&a)
                {
                    g.peer_addrs.insert(a);
                }
            }
        }
    }

    if shutdown.is_requested() {
        return Ok(());
    }

    // Nothing to do if we agree.
    if peer_tip == tip.to_hex() {
        return Ok(());
    }

    // A lower-height peer is not necessarily the losing branch.
    // First distinguish ordinary lag from a divergent fork.
    // Height alone is not fork choice. A shorter branch can carry more
    // cumulative work after difficulty retargeting.
    //
    // If the peer's advertised tip is one of our blocks, it is genuinely behind
    // and we keep the push path needed by peers behind NAT. Otherwise it is a
    // competing branch: fall through to the normal pull/reorg path so consensus
    // can compare cumulative work.
    let shorter_fork_from = if peer_h < our_h {
        let Some(ancestor) = common_ancestor(state, &mut stream, peer_h, &peer_tip) else {
            tracing::debug!(
                "peer {addr} has no discoverable common ancestor inside the reorg window"
            );
            return Ok(());
        };

        match shorter_peer_action(peer_h, ancestor) {
            ShorterPeerAction::PushFrom(from) => {
                // Same-chain lag: preserve the NAT-friendly push path.
                push_blocks_to(state, &mut stream, from, addr);
                return Ok(());
            }
            ShorterPeerAction::EvaluateFrom(from) => {
                tracing::info!(
                    "peer {addr} has shorter competing tip at height {peer_h}; \
                     evaluating from common ancestor {ancestor}"
                );
                Some(from)
            }
        }
    } else {
        None
    };

    // Fetch forward from the next height we can attach, not from tip − 1.
    // Starting at tip − 1 includes a block we already hold; apply_block
    // then returns BadHeight, applied stays 0, and every catch-up is
    // misread as a fork — which is how a node that was merely late ended
    // up in the reorg path after the lid opened.
    //
    // `our_h + 1` is wrong on an empty node: tip_height is then 0 by
    // default, and we would skip genesis.
    let mut from = match shorter_fork_from {
        Some(from) => from,
        None => {
            let g = state.lock().unwrap();
            next_needed_height(&g)
        }
    };
    let mut total_applied = 0usize;

    for _ in 0..64 {
        if shutdown.is_requested() {
            return Ok(());
        }

        let batch = nightfall_p2p::request_blocks(&mut stream, from, MAX_BLOCKS_PER_REQUEST)?;

        if shutdown.is_requested() {
            return Ok(());
        }

        if batch.is_empty() {
            break;
        }
        // Block heights came from the peer. `u64::MAX` has no successor;
        // stop this sync round instead of overflowing height arithmetic.
        let next_from = batch.last().and_then(|b| b.header.height.0.checked_add(1));

        let mut g = state.lock().unwrap();
        let applied = g.chain.try_ingest_blocks(batch, now_unix()).unwrap_or(0);
        if applied > 0 {
            total_applied += applied;
            g.bump_tip();
            let _ = g.persist();
            let Some(next_from) = next_from else {
                break;
            };
            from = next_from;
            continue;
        }
        drop(g);

        // Nothing connected. Either we already have those heights (a competing
        // block at our tip) or we are on a lighter fork. Find where we last
        // agreed and pull only the suffix — not the peer's chain from genesis,
        // which used to hit `our_len + MAX_REORG_DEPTH` and refuse a laptop
        // that had slept for a few hours.
        if peer_tip == {
            let g = state.lock().unwrap();
            g.chain.tip_hash().to_hex()
        } {
            break;
        }

        let Some(ancestor) = common_ancestor(state, &mut stream, peer_h, &peer_tip) else {
            tracing::debug!("peer {addr}: no common ancestor inside MAX_REORG_DEPTH");
            break;
        };
        let (trial, guard) = {
            let g = state.lock().unwrap();
            let our_tip = g.chain.tip_height().map(|h| h.0).unwrap_or(0);
            if ancestor > our_tip {
                tracing::warn!("peer {addr} diverges below a height we can rewind — not adopting");
                g.stalled_on_fork.store(true, Ordering::SeqCst);
                break;
            }
            let rewind = (our_tip - ancestor) as usize;
            g.fork_rewind.store(rewind as u64, Ordering::SeqCst);
            if rewind > nightfall_consensus::MAX_REORG_DEPTH {
                tracing::warn!(
                    "peer {addr} diverges {rewind} blocks back — past MAX_REORG_DEPTH, not adopting"
                );
                g.stalled_on_fork.store(true, Ordering::SeqCst);
                break;
            }
            if g.chain.is_pruned() && ancestor < g.chain.first_height {
                tracing::warn!(
                    "peer {addr} diverges below the prune horizon at height {} — not adopting",
                    g.chain.first_height
                );
                g.stalled_on_fork.store(true, Ordering::SeqCst);
                break;
            }
            let trial = match g.chain.prepare_suffix_trial(ancestor) {
                Ok(trial) => trial,
                Err(error) => {
                    tracing::warn!("peer {addr} reorg not prepared: {error}");
                    g.stalled_on_fork.store(true, Ordering::SeqCst);
                    break;
                }
            };
            (trial, Arc::clone(&g.reorg_in_flight))
        };

        let Some(_flight) = ReorgFlight::begin(&guard) else {
            tracing::debug!("peer {addr} diverges, but a reorg is already being verified");
            break;
        };

        let suffix = fetch_blocks_from(&mut stream, ancestor.saturating_add(1), peer_h)?;
        if suffix.is_empty() {
            break;
        }

        // Only the suffix is verified. The prefix stays in the live chain.
        let verdict = Chain::finish_suffix(trial, suffix, now_unix());

        let mut g = state.lock().unwrap();
        match verdict {
            Ok(Some(reorg)) => {
                if g.chain.splice_suffix(reorg) {
                    g.stalled_on_fork.store(false, Ordering::SeqCst);
                    g.fork_rewind.store(0, Ordering::SeqCst);
                    // Same reconciliation as the other reorg path above.
                    let dropped = g
                        .mempool
                        .unacceptable_ids(|tx| mempool_entry_still_ok(&g.chain, tx));
                    if !dropped.is_empty() {
                        let n = g.mempool.drop_ids(&dropped);
                        tracing::info!(
                            "reorg: dropped {n} mempool tx(s) the new branch invalidates"
                        );
                    }
                    g.bump_tip();
                    let _ = g.persist();
                    tracing::info!(
                        "reorged to heavier chain from {addr} — now {} blocks, work {}",
                        g.chain.block_count(),
                        g.chain.total_work
                    );
                } else {
                    tracing::debug!("peer {addr} chain lost the race — ours moved on meanwhile");
                }
            }
            Ok(None) => tracing::debug!("peer {addr} chain is not heavier"),
            Err(e) => {
                tracing::warn!("peer {addr} offered an invalid chain: {e}");
                if g.invalid_branch_until.len() < INVALID_BRANCH_MAX_PEERS {
                    g.invalid_branch_until
                        .insert(addr.to_string(), now_unix() + INVALID_BRANCH_BACKOFF_SECS);
                }
            }
        }
        break;
    }

    if total_applied > 0 {
        tracing::info!("synced +{total_applied} blocks from {addr}");
    }
    Ok(())
}

/// Hard ceiling on a single reorg pull. A peer advertising `u64::MAX` must
/// not make us allocate forever. ~100k blocks is more than two weeks at the
/// 15-second target — long enough for a closed laptop, short enough that a
/// liar is cut off.
pub const MAX_REORG_FETCH: usize = 100_000;

/// How many blocks to pull in `[from_height, peer_height]`, inclusive.
///
/// This used to be `min(peer_height + 1, our_len + MAX_REORG_DEPTH)` and was
/// fetched from genesis. A node 700 blocks behind on a one-block fork then
/// asked for a chain the acceptance rule would refuse as "too deep". The
/// caller now supplies the first height *after* the common ancestor, so the
/// cap is the suffix, not the whole history.
pub fn reorg_fetch_cap(peer_height: u64, from_height: u64) -> usize {
    if from_height > peer_height {
        return 0;
    }
    peer_height
        .saturating_sub(from_height)
        .saturating_add(1)
        .min(MAX_REORG_FETCH as u64) as usize
}

/// Advance past a height supplied by an untrusted peer.
///
/// `u64::MAX` has no successor, so it terminates pagination instead of
/// overflowing the node's height arithmetic.
pub fn next_fetch_height(height: u64) -> Option<u64> {
    height.checked_add(1)
}

/// Download blocks `[from_height ..= peer_height]` in pages.
/// A short page is not the end of the peer's chain: blocks may have been
/// trimmed to fit the P2P byte ceiling. Only the advertised height (or an
/// empty response handled by the caller) ends the download.
fn continue_fetch_after_page(received: usize, next_height: u64, peer_height: u64) -> bool {
    received > 0 && next_height <= peer_height
}

fn fetch_blocks_from(
    stream: &mut TcpStream,
    from_height: u64,
    peer_height: u64,
) -> anyhow::Result<Vec<nightfall_consensus::Block>> {
    let cap = reorg_fetch_cap(peer_height, from_height);
    let mut all = Vec::with_capacity(cap.min(4096));
    let mut from = from_height;

    while all.len() < cap {
        let batch = nightfall_p2p::request_blocks(stream, from, MAX_BLOCKS_PER_REQUEST)?;
        if batch.is_empty() {
            break;
        }
        let n = batch.len();
        let next_from = batch
            .last()
            .and_then(|b| next_fetch_height(b.header.height.0));
        all.extend(batch);
        let Some(next_from) = next_from else {
            break;
        };
        from = next_from;
        if !continue_fetch_after_page(n, from, peer_height) {
            break;
        }
    }
    if all.len() > cap {
        all.truncate(cap);
    }
    Ok(all)
}

/// How long a node will hold mining back while it believes it is behind.
///
/// This is a bound on *how wrong the belief may be*, not a tuning parameter.
/// Peers report a height, not a chain. On a fork the other side reports a
/// number that is unreachable from where we stand — not because we are behind,
/// but because we are somewhere else. Waiting for it means waiting forever, and
/// two nodes on opposite branches will do it to each other simultaneously.
///
/// That is exactly what happened: both chains stopped growing while every node
/// politely waited for the other. So the wait now expires. Mining on a chain
/// that turns out to be the lighter one wastes that miner's own electricity;
/// a network where nobody mines is broken for everyone.
///
/// Raised from 45 seconds to ten minutes in v0.6.0, because 45 was chosen to
/// escape a deadlock that no longer exists. Reorg verification used to run
/// under the node's global lock and could take half a minute on its own, so a
/// node could trivially go 45 seconds without its tip moving while perfectly
/// healthy — and then start mining on a tip the network had already left,
/// producing the fork the timeout was meant to resolve. With verification off
/// the lock, a tip that has not moved in ten minutes while a peer claims more
/// really is stuck, and the escape means what it says.
///
/// The clock measures *time without progress*, not time spent behind:
/// `bump_tip` resets it whenever our chain moves at all. A node that is
/// catching up, however far behind it is, never reaches this.
pub const MAX_CATCHUP_WAIT_SECS: u64 = 600;

/// A tip at most this old counts as current for [`mining_should_wait`]:
/// a node there is mining at today's difficulty, not forking off from the
/// past. An hour is 240 blocks at the 15-second target.
pub const RECENT_TIP_SECS: u64 = 3_600;

/// Wall-clock gap that means the process was frozen (laptop lid).
///
/// A healthy ticker writes once a second. Sixty seconds of silence is not a
/// slow hash, it is sleep. Shorter than [`PEER_HEIGHT_TTL_SECS`] so we notice
/// the lid before we trust a stale peer height and mine on it.
pub const SLEEP_GAP_SECS: u64 = 60;

/// How far behind the best peer we are, or `None` if we should mine anyway.
fn catchup_behind(inner: &NodeInner) -> Option<u64> {
    // A competing tip must not be extended. This is not the catch-up
    // timeout: waiting that out and mining again is how a one-block fork
    // became a stranded chain.
    if inner.stalled_on_fork.load(Ordering::SeqCst) || inner.reorg_in_flight.load(Ordering::SeqCst)
    {
        return Some(1);
    }
    // Devnet is deliberately usable as a local network of one. Never bypass
    // the fork/reorg guards above, or the public-network catch-up policy.
    if inner.network == NetworkId::Devnet && inner.sessions.is_empty() {
        return None;
    }
    mining_should_wait(
        inner.chain.block_count(),
        inner.chain.tip_height().map(|h| h.0).unwrap_or(0),
        inner.best_peer_height,
        inner.best_peer_seen,
        inner.behind_since,
        inner
            .chain
            .blocks
            .last()
            .map(|b| b.header.timestamp_unix)
            .unwrap_or(0),
        now_unix(),
    )
}

/// Whether mining must wait, and by how many blocks if a peer is actually
/// ahead. Pure so the sleep/startup cases can be tested without a node.
///
/// A chain we already have, with no fresh peer, must not be extended. That is
/// the lid-close fork: the process wakes, `best_peer_height` still equals our
/// tip, sockets are dead, and the first block we mine is a branch the seed
/// will never take. Genesis (empty chain) may mine — a network of one has to
/// start. After [`MAX_CATCHUP_WAIT_SECS`] we mine anyway so an isolated node
/// is not bricked.
#[allow(clippy::too_many_arguments)]
pub fn mining_should_wait(
    block_count: u64,
    our_height: u64,
    best_peer_height: u64,
    best_peer_seen: u64,
    behind_since: u64,
    tip_time: u64,
    now: u64,
) -> Option<u64> {
    let peer_fresh =
        best_peer_seen > 0 && now.saturating_sub(best_peer_seen) <= PEER_HEIGHT_TTL_SECS;

    if !peer_fresh {
        if block_count == 0 {
            return None;
        }
        if now.saturating_sub(behind_since) > MAX_CATCHUP_WAIT_SECS {
            return None;
        }
        return Some(1);
    }

    if best_peer_height <= our_height {
        return None;
    }
    // A claim nobody backs with blocks (audit NF-H-03). Any peer can say any
    // height in Hello, Status or InvBlock, and repeat it inside the TTL, so a
    // claim alone held a miner forever. `behind_since` moves with every block
    // we apply; when nothing arrived for MAX_CATCHUP_WAIT_SECS while our own
    // tip is recent, the claim is not a sync in progress — mine. A node whose
    // tip is old is really behind and keeps waiting, as explained below.
    let tip_recent = tip_time > 0 && now.saturating_sub(tip_time) <= RECENT_TIP_SECS;
    if tip_recent && now.saturating_sub(behind_since) > MAX_CATCHUP_WAIT_SECS {
        return None;
    }
    // No catch-up escape here for a stale tip, on purpose.
    //
    // MAX_CATCHUP_WAIT_SECS exists so an ISOLATED node is not bricked, and
    // isolation is already decided above by `peer_fresh`. Reaching this point
    // means a peer confirmed a greater height within PEER_HEIGHT_TTL_SECS, so
    // we are syncing, not alone -- and any initial sync takes far longer than
    // the 10 minute window. Applying the escape here made a node start mining
    // while hundreds of thousands of blocks behind, at the low historical
    // difficulty of its own stale tip, which forks it onto a private chain
    // exactly as this function's own doc comment warns.
    //
    // If the peer really does go away, its height goes stale, `peer_fresh`
    // turns false, and the escape above still applies.
    Some(best_peer_height - our_height)
}

/// Drop cached peer height and abort the current template. Called when the
/// wall clock jumps — the process was frozen and every socket is suspect.
fn apply_clock_jump(inner: &mut NodeInner) {
    if inner.chain.block_count() == 0 {
        inner.last_wall_tick.store(now_unix(), Ordering::Relaxed);
        return;
    }
    tracing::info!("wall clock jumped — holding mining until a peer confirms the tip");
    inner.tip_epoch.fetch_add(1, Ordering::SeqCst);
    inner.best_peer_height = 0;
    inner.best_peer_seen = 0;
    inner.behind_since = now_unix();
    inner.last_wall_tick.store(now_unix(), Ordering::Relaxed);
}

pub fn blocks_behind(state: &SharedState) -> Option<u64> {
    let g = state.lock().ok()?;
    catchup_behind(&g)
}

const MAX_MINING_THREADS: usize = 64;

/// Local GPU build only: mine with the Apple GPU instead of CPU threads.
///
/// One switch per process (Core runs one node). Read at every template, so
/// turning it on or off lands without a restart. Without the `gpu` feature
/// the flag exists but is never acted on.
pub static GPU_MINING: AtomicBool = AtomicBool::new(false);

/// GPU batches dispatched since start (diagnostics and tests).
pub static GPU_BATCHES: AtomicU64 = AtomicU64::new(0);

/// Whether this binary was built with the GPU backend at all.
pub const GPU_AVAILABLE: bool = cfg!(all(
    feature = "gpu",
    any(target_os = "macos", windows, target_os = "linux")
));

/// Nonces per GPU dispatch. 128 × 32 MiB = 4 GiB; measured on an M3 Pro this
/// is where the rate stops climbing (~1,770 H/s). `NF_GPU_BATCH` overrides.
#[cfg(all(
    feature = "gpu",
    any(target_os = "macos", windows, target_os = "linux")
))]
fn gpu_batch() -> usize {
    std::env::var("NF_GPU_BATCH")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| (1..=512).contains(n))
        .unwrap_or(128)
}

/// Mine one template on the GPU.
///
/// `Ok(None)` when told to stop, `Err` when the GPU cannot be used — the
/// caller then falls back to the CPU. A GPU hit is never trusted: it is
/// recomputed with the consensus hasher, and a mismatch is an error that
/// switches the GPU off, so a driver or kernel fault can at worst waste time,
/// never put an invalid block on the network.
#[cfg(all(
    feature = "gpu",
    any(target_os = "macos", windows, target_os = "linux")
))]
fn mine_gpu(
    slot: &mut Option<nightfall_gpu::GpuHasher>,
    preimage: &[u8],
    difficulty: u64,
    start_nonce: u64,
    params: nightfall_types::PowParams,
    should_stop: &dyn Fn() -> bool,
    hash_counter: &AtomicU64,
) -> Result<Option<(u64, nightfall_types::Hash256)>, String> {
    if slot.as_ref().map(|g| g.params()) != Some(params) {
        let gpu = nightfall_gpu::GpuHasher::new(params, gpu_batch())?;
        tracing::info!(
            "GPU mining on {} — {} nonces per batch, {} MiB",
            gpu.device_name(),
            gpu.batch(),
            gpu.memory_bytes() / (1024 * 1024)
        );
        *slot = Some(gpu);
    }
    let gpu = slot.as_mut().expect("just initialised");
    let batch = gpu.batch() as u64;
    let mut nonce = start_nonce;
    let mut nonces = Vec::with_capacity(batch as usize);
    loop {
        if should_stop() || !GPU_MINING.load(Ordering::Relaxed) {
            return Ok(None);
        }
        nonces.clear();
        nonces.extend((0..batch).map(|i| nonce.wrapping_add(i)));
        nonce = nonce.wrapping_add(batch);
        let hashes = gpu.hash_batch(preimage, &nonces);
        if let Some(e) = gpu.take_error() {
            *slot = None;
            return Err(e);
        }
        hash_counter.fetch_add(batch, Ordering::Relaxed);
        GPU_BATCHES.fetch_add(1, Ordering::Relaxed);
        for (n, h) in nonces.iter().zip(hashes) {
            if nightfall_crypto::meets_difficulty(h, difficulty) {
                let check = nightfall_crypto::nighthash(preimage, *n, params);
                if check != h {
                    return Err(format!("GPU hash for nonce {n} disagrees with the CPU"));
                }
                return Ok(Some((*n, h)));
            }
        }
    }
}

fn initial_mining_threads() -> usize {
    std::env::var("NF_MINING_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(default_threads)
        .clamp(1, MAX_MINING_THREADS)
}

fn mining_loop(state: SharedState, shutdown: Arc<Shutdown>) {
    let threads = state
        .lock()
        .ok()
        .map(|g| g.mining_threads.load(Ordering::Relaxed).max(1))
        .unwrap_or_else(default_threads);

    {
        let params = state
            .lock()
            .map(|g| g.chain.pow_params())
            .unwrap_or_else(|_| nightfall_types::NetworkId::Devnet.pow_params());
        tracing::info!(
            "mining loop started — {threads} thread(s), {} MiB per thread, {} MiB total",
            params.memory_kib / 1024,
            nightfall_crypto::mining_memory_bytes(params, threads) / (1024 * 1024)
        );
    }

    #[cfg(all(
        feature = "gpu",
        any(target_os = "macos", windows, target_os = "linux")
    ))]
    let mut gpu_slot: Option<nightfall_gpu::GpuHasher> = None;

    loop {
        if shutdown.is_requested() {
            break;
        }

        let (enabled, tip_epoch, epoch_now, last_tick) = {
            let mut g = state.lock().unwrap();
            let now = now_unix();
            let last = g.last_wall_tick.load(Ordering::Relaxed);
            if now.saturating_sub(last) > SLEEP_GAP_SECS {
                apply_clock_jump(&mut g);
            }
            (
                g.mining_enabled.load(Ordering::SeqCst),
                Arc::clone(&g.tip_epoch),
                g.tip_epoch.load(Ordering::SeqCst),
                g.last_wall_tick.load(Ordering::Relaxed),
            )
        };

        if !enabled {
            if shutdown.wait_timeout(Duration::from_millis(300)) {
                break;
            }
            continue;
        }

        // Do not mine on a chain we know is not the current one.
        //
        // Every block mined while behind a peer is built on a tip that peer has
        // already moved past, so it lands on a branch that loses the moment the
        // two reconcile. The work is not merely wasted, it actively deepens a
        // fork — and it happens exactly when someone is most likely to press
        // Start: right after opening the wallet, before the first sync lands.
        //
        // An existing chain with no *fresh* peer is the same trap: after the
        // lid opens, sockets are dead and the cached height still matches, so
        // "no one is ahead" is a lie. Genesis may mine (a network of one has
        // to start). After MAX_CATCHUP_WAIT_SECS an isolated node mines too.
        if let Some(behind) = blocks_behind(&state) {
            tracing::debug!("holding off mining — {behind} block(s) behind a peer");
            state
                .lock()
                .unwrap()
                .mining_idle_reason
                .store(1, Ordering::Relaxed);
            if shutdown.wait_timeout(Duration::from_secs(1)) {
                break;
            }
            continue;
        }

        // --- build template under the lock (cheap) ---
        //
        // One unusable mempool entry used to stop this node mining outright:
        // the whole template was discarded, we slept a second, and tried the
        // same doomed set again. Now the offender is dropped and the block is
        // built without it.
        let template: Option<BlockTemplate> = {
            let mut g = state.lock().unwrap();
            let built = match &g.miner {
                None => None,
                Some(miner) => {
                    let txs = g
                        .mempool
                        .select_for_block(nightfall_consensus::MAX_TXS_PER_BLOCK - 1);
                    match g.chain.build_template_filtering(miner, txs, now_unix()) {
                        Ok((t, dropped)) => Some((t, dropped)),
                        Err(e) => {
                            // Nothing left to blame on a transaction: this is
                            // the chain itself refusing, and it is worth a
                            // warning every time.
                            tracing::warn!("template: {e}");
                            None
                        }
                    }
                }
            };
            match built {
                None => None,
                Some((t, dropped)) => {
                    if !dropped.is_empty() {
                        let n = g.mempool.drop_ids(&dropped);
                        tracing::warn!(
                            "dropped {n} unusable transaction(s) from the mempool; \
                             mining continues"
                        );
                    }
                    Some(t)
                }
            }
        };

        let Some(template) = template else {
            state
                .lock()
                .unwrap()
                .mining_idle_reason
                .store(2, Ordering::Relaxed);
            if shutdown.wait_timeout(Duration::from_secs(1)) {
                break;
            }
            continue;
        };
        state
            .lock()
            .unwrap()
            .mining_idle_reason
            .store(0, Ordering::Relaxed);

        // --- hash WITHOUT the lock ---
        let difficulty = template.header.difficulty;
        let preimage = template.header.pow_preimage();
        let pow_params = {
            let g = state.lock().unwrap();
            g.chain.pow_params()
        };
        let (mining_flag, hash_counter, found_counter) = {
            let g = state.lock().unwrap();
            (
                Arc::clone(&g.mining_enabled),
                Arc::clone(&g.hashes_total),
                Arc::clone(&g.blocks_found),
            )
        };

        let should_stop = || {
            if now_unix().saturating_sub(last_tick) > SLEEP_GAP_SECS {
                return true;
            }
            shutdown.is_requested()
                || tip_epoch.load(Ordering::SeqCst) != epoch_now
                || !mining_flag.load(Ordering::SeqCst)
        };

        let threads = state
            .lock()
            .ok()
            .map(|g| g.mining_threads.load(Ordering::Relaxed).max(1))
            .unwrap_or(1)
            .clamp(1, MAX_MINING_THREADS);
        let start_nonce: u64 = rand::random();

        // GPU first when switched on (local build only). Measured on an M3 Pro,
        // CPU threads alongside the GPU *lower* the total — both fight over the
        // same memory bandwidth — so the GPU replaces them rather than joining.
        #[cfg(all(
            feature = "gpu",
            any(target_os = "macos", windows, target_os = "linux")
        ))]
        let gpu_result = if GPU_MINING.load(Ordering::Relaxed) {
            match mine_gpu(
                &mut gpu_slot,
                &preimage,
                difficulty,
                start_nonce,
                pow_params,
                &should_stop,
                hash_counter.as_ref(),
            ) {
                Ok(found) => Some(found),
                Err(e) => {
                    tracing::warn!("GPU mining switched off, using CPU threads: {e}");
                    GPU_MINING.store(false, Ordering::Relaxed);
                    gpu_slot = None;
                    None
                }
            }
        } else {
            // Off: give the 4 GiB workspace back.
            gpu_slot = None;
            None
        };
        #[cfg(not(all(
            feature = "gpu",
            any(target_os = "macos", windows, target_os = "linux")
        )))]
        let gpu_result: Option<Option<(u64, nightfall_types::Hash256)>> = None;

        let found = match gpu_result {
            Some(found) => found,
            None => mine_parallel(
                &preimage,
                difficulty,
                start_nonce,
                pow_params,
                threads,
                &should_stop,
                Some(hash_counter.as_ref()),
            ),
        };
        let Some((nonce, _hash)) = found else {
            // Tip moved or mining was switched off — rebuild on the new tip.
            continue;
        };

        if shutdown.is_requested() {
            break;
        }

        let block = template.clone().seal(nonce);

        // --- submit under the lock (cheap) ---
        let mut g = state.lock().unwrap();

        if shutdown.is_requested() {
            break;
        }
        let now = now_unix();
        if now.saturating_sub(g.last_wall_tick.load(Ordering::Relaxed)) > SLEEP_GAP_SECS {
            apply_clock_jump(&mut g);
            tracing::debug!("discarding block found after a clock jump");
            continue;
        }
        if catchup_behind(&g).is_some() {
            tracing::debug!("discarding block found while we should not have been mining");
            continue;
        }
        if g.chain.tip_hash() != template.built_on {
            tracing::debug!("template went stale before submission, discarding");
            continue;
        }
        match g.chain.apply_block(block.clone(), now_unix()) {
            Ok(()) => {
                g.mempool.remove_included(&block);
                g.mempool.expire(now_unix());
                g.bump_tip();
                found_counter.fetch_add(1, Ordering::Relaxed);
                let _ = g.persist();
                tracing::info!(
                    "mined block {} hash={} kernels={} difficulty={}",
                    block.header.height.0,
                    block.hash(),
                    block.body.kernels.len(),
                    difficulty
                );
                g.announce_block(block);
            }
            Err(e) => tracing::warn!("our own block was rejected: {e}"),
        }
    }
}

#[cfg(test)]
mod ibd_claim_tests {
    use super::{
        continue_fetch_after_page, next_ibd_claim, next_ibd_claim_after_short_page, IBD_MAX_AHEAD,
        IBD_PAGE,
    };

    #[test]
    fn distinct_pages_then_rewind_at_the_cap() {
        let mut ibd_from = 0u64;
        let next = 100u64;
        let a = next_ibd_claim(next, &mut ibd_from);
        let b = next_ibd_claim(next, &mut ibd_from);
        let c = next_ibd_claim(next, &mut ibd_from);
        assert_eq!(a, 100);
        assert_eq!(b, 100 + IBD_PAGE);
        assert_eq!(c, 100 + IBD_PAGE * 2);
        assert_eq!(b - a, IBD_PAGE);

        // Past the ahead-cap we re-request the hole instead of running away.
        ibd_from = next + IBD_MAX_AHEAD;
        let rewind = next_ibd_claim(next, &mut ibd_from);
        assert_eq!(rewind, next);
    }

    #[test]
    fn claim_pointer_catches_up_after_ingest() {
        let mut ibd_from = 50;
        let advanced = next_ibd_claim(200, &mut ibd_from);
        assert_eq!(advanced, 200);
        assert_eq!(ibd_from, 200 + IBD_PAGE);
    }

    #[test]
    fn short_wire_page_reclaims_immediate_missing_height() {
        let mut cursor = 0;

        assert_eq!(next_ibd_claim(0, &mut cursor), 0);
        assert_eq!(cursor, IBD_PAGE);

        assert_eq!(next_ibd_claim_after_short_page(3, &mut cursor), 3);

        assert_eq!(next_ibd_claim_after_short_page(6, &mut cursor), 6);

        assert_eq!(cursor, 6 + IBD_PAGE);
    }

    #[test]
    fn regular_full_pages_stay_parallel() {
        let mut cursor = 0;

        assert_eq!(next_ibd_claim(0, &mut cursor), 0);
        assert_eq!(next_ibd_claim(0, &mut cursor), IBD_PAGE);
        assert_eq!(next_ibd_claim(0, &mut cursor), IBD_PAGE * 2);
    }

    #[test]
    fn short_page_does_not_end_a_long_fork_fetch() {
        assert!(continue_fetch_after_page(3, 103, 2_000));
        assert!(continue_fetch_after_page(1, 2_000, 2_000));

        assert!(!continue_fetch_after_page(3, 2_001, 2_000));
        assert!(!continue_fetch_after_page(0, 103, 2_000));
    }

    #[test]
    fn short_page_claim_saturates_near_u64_limit() {
        let mut cursor = u64::MAX;

        assert_eq!(
            next_ibd_claim_after_short_page(u64::MAX - 2, &mut cursor),
            u64::MAX - 2
        );

        assert_eq!(cursor, u64::MAX);
    }
}

#[cfg(test)]
mod sync_hold_tests {
    use super::{classify_sync_hold, SyncHold};

    #[test]
    fn lag_is_a_distance() {
        assert_eq!(
            classify_sync_hold(false, false, 0, 100, 847, Some(747)),
            SyncHold::CatchingUp(747)
        );
        assert_eq!(
            classify_sync_hold(false, false, 0, 100, 100, None),
            SyncHold::Synced
        );
    }

    #[test]
    fn a_fork_is_not_one_block_behind() {
        assert_eq!(
            classify_sync_hold(true, false, 0, 17975, 17975, Some(1)),
            SyncHold::CompetingTip { reorging: false }
        );
        assert_eq!(
            classify_sync_hold(true, true, 4, 13000, 13004, Some(1)),
            SyncHold::CompetingTip { reorging: true }
        );
    }

    #[test]
    fn a_deep_fork_is_a_dead_branch() {
        let hold = classify_sync_hold(true, false, 800, 17_000, 17_100, Some(1));
        assert_eq!(hold, SyncHold::DeadBranch { gap: 800 });
    }

    /// Issue #40: far behind is not deep. The status that 1.0.5 reported for
    /// that node — stalled, rewind 0, 4,607 blocks behind — is a competing
    /// tip, not a dead branch.
    #[test]
    fn lag_alone_never_makes_a_dead_branch() {
        let hold = classify_sync_hold(true, false, 0, 280_537, 285_144, Some(1));
        assert_eq!(hold, SyncHold::CompetingTip { reorging: false });
        let hold = classify_sync_hold(true, false, 0, 12_000, 17_976, Some(1));
        assert_eq!(hold, SyncHold::CompetingTip { reorging: false });
    }
}

#[cfg(test)]
mod reorg_fetch_throttle_tests {
    use super::{claim_reorg_fetch_slot, REORG_FETCH_COOLDOWN_SECS, REORG_FETCH_MAX_PEERS};
    use std::collections::HashMap;

    #[test]
    fn failed_peer_does_not_suppress_different_reorg_peer() {
        let mut slots = HashMap::new();
        let now = 1_000;

        assert!(claim_reorg_fetch_slot(&mut slots, "127.0.0.1:10001", now));

        // Repeated work from the same peer is throttled.
        assert!(!claim_reorg_fetch_slot(
            &mut slots,
            "127.0.0.1:10001",
            now + 1
        ));

        // Critical regression check: the first peer must not consume a
        // node-global slot and suppress an independent candidate peer.
        assert!(claim_reorg_fetch_slot(
            &mut slots,
            "127.0.0.1:10002",
            now + 1
        ));

        // Once the cooldown expires, the original peer may be tried again.
        assert!(claim_reorg_fetch_slot(
            &mut slots,
            "127.0.0.1:10001",
            now + REORG_FETCH_COOLDOWN_SECS
        ));
    }

    #[test]
    fn reorg_fetch_slots_are_bounded_under_peer_churn() {
        let mut slots = HashMap::new();
        let now = 2_000;

        for i in 0..REORG_FETCH_MAX_PEERS {
            let addr = format!("127.0.0.1:{}", 20_000 + i);
            assert!(claim_reorg_fetch_slot(&mut slots, &addr, now));
        }

        assert_eq!(slots.len(), REORG_FETCH_MAX_PEERS);

        // A churned extra peer must not grow the cooldown map without bound.
        assert!(!claim_reorg_fetch_slot(
            &mut slots,
            "127.0.0.1:29999",
            now + 1
        ));
        assert_eq!(slots.len(), REORG_FETCH_MAX_PEERS);

        // After the cooldown expires, stale entries are removed and recovery
        // attempts can proceed again.
        assert!(claim_reorg_fetch_slot(
            &mut slots,
            "127.0.0.1:29999",
            now + REORG_FETCH_COOLDOWN_SECS
        ));
        assert_eq!(slots.len(), 1);
    }
}

#[cfg(test)]
mod bounded_shutdown_wip_tests {
    use super::Workers;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn shutdown_returns_at_deadline_then_joins_when_worker_exits() {
        let workers = Workers::new();
        let (tx, rx) = mpsc::channel::<()>();
        workers.spawn(move || {
            let _ = rx.recv_timeout(Duration::from_secs(3));
        });
        workers.stop_accepting();
        assert!(workers.join_all_bounded(Duration::from_millis(10)).is_err());
        tx.send(()).expect("release pending worker");
        assert!(workers.join_all_bounded(Duration::from_secs(2)).is_ok());
    }
}

// Additional adversarial post-activation tests for PR #10.
// No production consensus changes.
#[cfg(test)]
mod post_activation_fork_choice_property_tests {
    use super::{
        ancestor_search_window, highest_common_within, shorter_peer_action, ShorterPeerAction,
    };

    #[test]
    fn rewind_window_remains_correct_across_activation_and_overflow() {
        let depth = nightfall_consensus::MAX_REORG_DEPTH as u64;

        for ours in [499_999_u64, 500_000, 500_001, 500_500, 2_000_000, u64::MAX] {
            for gap in [0, 1, 2, depth.saturating_sub(1), depth, depth + 1, 1_000] {
                let peer = ours.saturating_sub(gap);
                let rewind = ours - peer;

                let expected = if rewind > depth {
                    None
                } else {
                    Some((peer, (depth - rewind).min(peer)))
                };

                assert_eq!(
                    ancestor_search_window(ours, peer),
                    expected,
                    "ours={ours}, peer={peer}"
                );
            }

            let ahead = ours.saturating_add(10_000);

            assert_eq!(
                ancestor_search_window(ours, ahead),
                Some((ours, depth.min(ours)))
            );
        }
    }

    #[test]
    fn highest_common_is_exhaustive_on_small_synthetic_chains() {
        for start in 0..=160_u64 {
            for window in [0, 1, 2, 3, 7, 13, 31, 65, 500] {
                // start+1 means no shared block exists.
                for common in 0..=start + 1 {
                    let exists = common <= start;

                    let expected = if exists && start - common <= window.min(start) {
                        Some(common)
                    } else {
                        None
                    };

                    let mut probes = 0_u32;

                    let observed = highest_common_within(start, window, |height| {
                        probes += 1;
                        Some(exists && height <= common)
                    });

                    assert_eq!(
                        observed, expected,
                        "start={start}, window={window}, common={common}"
                    );

                    assert!(probes <= 32, "probe budget exceeded: {probes}");
                }
            }
        }
    }

    #[test]
    fn postfork_boundary_and_probe_budget_are_bounded() {
        for start in [500_000_u64, 500_001, 500_500, 1_000_000, u64::MAX] {
            for back in [0, 1, 2, 3, 127, 255, 499, 500, 501] {
                let shared = start - back;
                let mut probes = 0_u32;

                let answer = highest_common_within(start, 500, |height| {
                    probes += 1;
                    Some(height <= shared)
                });

                assert_eq!(answer, if back <= 500 { Some(shared) } else { None });

                assert!(probes <= 24, "unbounded probing at {start}: {probes}");
            }
        }
    }

    #[test]
    fn missing_peer_answers_always_fail_closed() {
        let mut normal_probes = 0;

        let expected = highest_common_within(500_500, 500, |height| {
            normal_probes += 1;
            Some(height <= 500_123)
        });

        assert_eq!(expected, Some(500_123));

        for missing_at in 1..=normal_probes {
            let mut index = 0;

            let actual = highest_common_within(500_500, 500, |height| {
                index += 1;

                if index == missing_at {
                    None
                } else {
                    Some(height <= 500_123)
                }
            });

            assert_eq!(actual, None, "failed probe #{missing_at} was accepted");
        }
    }

    #[test]
    fn shorter_divergent_branch_is_never_classified_as_lag() {
        for peer in [0_u64, 1, 2, 499_999, 500_000, 500_001, 600_000] {
            for back in [0, 1, 2, 100, 500, 1_000] {
                let ancestor = peer.saturating_sub(back);

                let expected = if ancestor == peer {
                    ShorterPeerAction::PushFrom(peer)
                } else {
                    ShorterPeerAction::EvaluateFrom(ancestor + 1)
                };

                assert_eq!(shorter_peer_action(peer, ancestor), expected);
            }
        }
    }
}

#[cfg(test)]
mod branch_candidate_tests {
    use super::*;
    use nightfall_crypto::WalletKeys;

    #[test]
    fn only_a_block_with_a_known_recent_parent_is_worth_a_hash() {
        // NF-H-02: until 2.0.1 a made-up parent still bought a 32 MiB hash.
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        let miner = WalletKeys::from_seed([7; 32]).address();
        for i in 0..4u64 {
            chain
                .mine_block(&miner, vec![], 1_800_000_000 + i * 15)
                .unwrap();
        }
        let branch = HashMap::new();
        let tip = chain.blocks.last().unwrap().clone();

        // A sibling of our tip: its parent is a recent block of ours.
        let mut sibling = tip.clone();
        sibling.header.nonce ^= 1;
        assert_eq!(
            branch_candidate_in(&chain, &branch, &sibling),
            BranchCandidate::Yes
        );

        // Same block on a parent nobody has: dropped without a hash.
        let mut orphan = tip.clone();
        orphan.header.prev_hash = nightfall_types::Hash256([0xab; 32]);
        assert_eq!(
            branch_candidate_in(&chain, &branch, &orphan),
            BranchCandidate::Orphan
        );

        // Difficulty zero is malformed whatever the parent.
        let mut free = sibling.clone();
        free.header.difficulty = 0;
        assert_eq!(
            branch_candidate_in(&chain, &branch, &free),
            BranchCandidate::Malformed
        );

        // A child of a block already in the branch buffer is a candidate.
        let mut buffered = HashMap::new();
        buffered.insert(sibling.header.prev_hash.0, sibling.clone());
        let mut child = tip.clone();
        child.header.height = nightfall_types::Height(tip.header.height.0 + 1);
        child.header.prev_hash = sibling.hash();
        assert_eq!(
            branch_candidate_in(&chain, &buffered, &child),
            BranchCandidate::Yes
        );
    }

    #[test]
    fn the_branch_hash_budget_runs_out() {
        let mut budget = PowBudget::new();
        let mut granted = 0;
        for _ in 0..100 {
            if budget.take(1) {
                granted += 1;
            }
        }
        assert_eq!(granted, PowBudget::BURST as usize);
    }
}
