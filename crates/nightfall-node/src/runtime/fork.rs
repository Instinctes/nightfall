//! Whose chain is heavier, and what follows from the answer.
//!
//! Peers report a height and a tip hash. Neither says which chain has more
//! work, so whenever a peer's tip is not on our chain the two branches have to
//! be compared: find where they part, read the peer's blocks from there, add
//! up the work. This module does that on any connection, inbound ones too, and
//! remembers the answer per peer.
//!
//! Until 2.0.2 only outbound peers were ever compared, and nothing was
//! remembered. A seed therefore could not learn a heavier branch from a miner
//! behind a router (issue #141), and a peer stuck on an old branch was
//! downloaded again every 15 seconds.

use super::*;
use nightfall_consensus::{BlockHeader, MAX_REORG_DEPTH};
use nightfall_types::{Hash256, MAX_FUTURE_DRIFT_SECS};
use std::cell::RefCell;
use std::collections::VecDeque;

/// Fork comparisons running at once on connections strangers opened to us.
/// Peers we dialled ourselves are not counted, so inbound peers can never use
/// up the room a comparison with a seed needs.
const MAX_INBOUND_CHECKS: usize = 4;
/// Longest a comparison may take on a connection we opened, and on one a
/// stranger opened.
const OUTBOUND_CHECK_LIMIT: Duration = Duration::from_secs(600);
const INBOUND_CHECK_LIMIT: Duration = Duration::from_secs(120);
/// Once a branch is heavier than ours and at least this long, the rest of it
/// is ordinary catch-up and does not have to be held in memory first.
const ENOUGH_SUFFIX: usize = 2_048;
/// Most memory one downloaded branch may take.
const MAX_SUFFIX_BYTES: usize = 64 * 1024 * 1024;
/// Blocks looked at to estimate the work of a long branch we could not switch
/// to anyway, before reading all of it.
const ESTIMATE_SAMPLES: u64 = 16;
/// Proof-of-work samples that back the claim "that branch is heavier" when we
/// cannot switch to it and so never validate it in full.
const DEEP_POW_SAMPLES: usize = 16;
/// Comparisons with one peer that may fail in a row before its blocks no
/// longer pause mining.
const UNRESOLVED_LIMIT: u32 = 3;
const MAX_FORK_RECORDS: usize = 4_096;
const RECORD_TTL_SECS: u64 = 2 * 60 * 60;

/// Blocks a node mines without any peer having them before it stops and waits
/// for one.
///
/// A branch deeper than [`MAX_REORG_DEPTH`] can never be left again without a
/// resync. Stopping short of that keeps every split repairable: the next peer
/// with a heavier chain is simply followed. The remaining 100 blocks are room
/// for blocks other nodes on the same branch may add.
pub const SOLO_RUN_LIMIT: u64 = 400;

/// What comparing chains with a peer came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForkOutcome {
    /// Same chain now, or never a fork.
    Settled,
    /// The peer's branch, which starts at `first`, does not have more work
    /// than ours. It needs at least `blocks_to_win` more blocks before that
    /// can change.
    Lighter { first: u64, blocks_to_win: u64 },
    /// Heavier on paper, but it breaks a rule.
    Invalid,
    /// The branches part further back than this node may rewind.
    TooDeep { first: u64, heavier: bool },
    /// No answer: connection lost, peer moved on, another reorg running.
    Unresolved,
}

struct ForkRecord {
    outcome: ForkOutcome,
    /// Earlier answers of the same kind in a row.
    strikes: u32,
    /// Height the peer claimed when it was compared.
    height: u64,
    at: u64,
    /// Not compared again before this time.
    until: u64,
}

impl ForkRecord {
    /// A lighter branch has grown enough that it might have overtaken us.
    fn may_have_overtaken(&self, height: u64) -> bool {
        match self.outcome {
            ForkOutcome::Lighter { blocks_to_win, .. } => {
                height >= self.height.saturating_add(blocks_to_win)
            }
            _ => false,
        }
    }
}

struct PeerClaim {
    height: u64,
    seen: u64,
    /// Since when this peer has claimed more than we have without one of its
    /// blocks extending our chain. 0 while it claims no more than we have.
    unbacked_since: u64,
}

/// Per-peer memory of chain comparisons and height claims.
///
/// Peers are keyed by the address we dial, or by IP for connections they
/// opened, so reconnecting does not start from a clean slate.
#[derive(Default)]
pub(super) struct ForkBook {
    records: HashMap<String, ForkRecord>,
    claims: HashMap<String, PeerClaim>,
    /// Comparisons in progress; the value says whether we dialled the peer.
    running: HashMap<String, bool>,
    /// When a peer last sent blocks that do not connect to our tip.
    foreign_blocks_at: u64,
}

impl ForkBook {
    fn clear(&mut self) {
        self.records.clear();
        self.claims.clear();
        self.foreign_blocks_at = 0;
    }

    /// The peer's branch was compared and lost. Its height is no reason to
    /// wait, and its blocks are not worth asking for, until it may have
    /// overtaken us or the answer has aged.
    pub(super) fn discounted(&self, key: &str, height: u64, now: u64) -> bool {
        self.records.get(key).is_some_and(|r| {
            now < r.until
                && !r.may_have_overtaken(height)
                && matches!(
                    r.outcome,
                    ForkOutcome::Lighter { .. }
                        | ForkOutcome::Invalid
                        | ForkOutcome::TooDeep { heavier: false, .. }
                )
        })
    }

    /// The peer's chain parts from ours further back than we can rewind.
    pub(super) fn out_of_reach(&self, key: &str) -> bool {
        self.records
            .get(key)
            .is_some_and(|r| matches!(r.outcome, ForkOutcome::TooDeep { .. }))
    }

    /// The peer is on a branch the network left. Hearing from it is not
    /// hearing from the network.
    fn off_network(&self, key: &str) -> bool {
        self.records.get(key).is_some_and(|r| {
            matches!(
                r.outcome,
                ForkOutcome::Invalid | ForkOutcome::TooDeep { heavier: false, .. }
            )
        })
    }

    /// Whether blocks from this peer that do not connect may pause mining.
    /// Not when comparing with it keeps failing: sending unconnected blocks
    /// and then not answering must not be a way to stop a miner.
    fn may_hold(&self, key: &str) -> bool {
        !self.records.get(key).is_some_and(|r| {
            r.outcome == ForkOutcome::Unresolved && r.strikes + 1 >= UNRESOLVED_LIMIT
        })
    }

    /// Some peer has delivered blocks of a branch other than ours.
    fn has_foreign_branch(&self, now: u64) -> bool {
        now.saturating_sub(self.foreign_blocks_at) < RECORD_TTL_SECS
            || self
                .records
                .values()
                .any(|r| r.outcome != ForkOutcome::Unresolved)
    }

    /// Take the right to compare chains with this peer now. The answer says
    /// whether to use the live session instead of a second connection.
    pub(super) fn begin(
        &mut self,
        slots: &mut HashMap<String, u64>,
        key: &str,
        outbound: bool,
        height: u64,
        now: u64,
    ) -> Option<bool> {
        if self.running.contains_key(key) {
            return None;
        }
        if !outbound && self.running.values().filter(|out| !**out).count() >= MAX_INBOUND_CHECKS {
            return None;
        }
        self.records
            .retain(|_, r| now.saturating_sub(r.until) < RECORD_TTL_SECS);
        let record = self.records.get(key);
        if let Some(r) = record {
            if r.may_have_overtaken(height) {
                // Mining may be waiting for this one: do not sit out the full
                // cooldown, unless the peer has cried wolf a few times.
                let gap = if r.strikes < 3 {
                    4
                } else {
                    REORG_FETCH_COOLDOWN_SECS
                };
                if now < r.at.saturating_add(gap) {
                    return None;
                }
                slots.remove(key);
            } else if now < r.until {
                return None;
            }
        }
        // A second connection can be refused where the first one stands: the
        // peer may be full, or allow only so many per address. After a failure
        // every other attempt goes over the session we already have.
        let retry_in_session =
            record.is_some_and(|r| r.outcome == ForkOutcome::Unresolved && r.strikes % 2 == 0);
        if !claim_reorg_fetch_slot(slots, key, now) {
            return None;
        }
        self.running.insert(key.to_string(), outbound);
        Some(!outbound || retry_in_session)
    }

    /// Record an answer. Returns how many like it came directly before.
    pub(super) fn finish(&mut self, key: &str, height: u64, outcome: ForkOutcome, now: u64) -> u32 {
        self.running.remove(key);
        if outcome == ForkOutcome::Settled {
            self.records.remove(key);
            return 0;
        }
        let strikes = match self.records.get(key) {
            Some(r) if std::mem::discriminant(&r.outcome) == std::mem::discriminant(&outcome) => {
                r.strikes.saturating_add(1)
            }
            _ => 0,
        };
        let doubled = |base: u64, cap: u64| (base << strikes.min(8)).min(cap);
        let wait = match outcome {
            ForkOutcome::Settled => 0,
            ForkOutcome::Lighter { .. } => doubled(REORG_FETCH_COOLDOWN_SECS, 600),
            ForkOutcome::Invalid | ForkOutcome::TooDeep { heavier: false, .. } => {
                doubled(INVALID_BRANCH_BACKOFF_SECS, 3_600)
            }
            ForkOutcome::TooDeep { heavier: true, .. } => 1_800,
            ForkOutcome::Unresolved => doubled(REORG_FETCH_COOLDOWN_SECS, 120),
        };
        if self.records.len() >= MAX_FORK_RECORDS && !self.records.contains_key(key) {
            self.records.retain(|_, r| r.until > now);
            if self.records.len() >= MAX_FORK_RECORDS {
                return strikes;
            }
        }
        self.records.insert(
            key.to_string(),
            ForkRecord {
                outcome,
                strikes,
                height,
                at: now,
                until: now.saturating_add(wait),
            },
        );
        strikes
    }
}

/// A fork this node cannot leave by itself, proven by a heavier branch that
/// parts from ours below what we can rewind.
#[derive(Clone, Copy, Debug)]
pub(super) struct DeadBranch {
    /// Our first block the heavier branch does not have.
    first: u64,
    hash: Hash256,
    /// A built-in seed is on the heavier branch.
    by_seed: bool,
}

/// Whether a heavier chain that split off out of reach means that *we* are on
/// the dead branch.
///
/// Neither side can switch, so work alone does not say which one the network is
/// on. The built-in seeds do: as long as one of them is on our chain, a lone
/// peer with a heavier one is reported and otherwise ignored. If it were
/// believed, whoever mines the longest in private could stop every miner with
/// one connection each.
fn dead_branch_is_ours(shown_by_seed: bool, seed_agrees_with_us: bool) -> bool {
    shown_by_seed || !seed_agrees_with_us
}

/// Memory key for a session. Outbound: the address we dial. Inbound: the IP,
/// so a new source port is not a new peer. Loopback keeps the port, because
/// several nodes on one machine are several peers.
pub(super) fn peer_key(session_key: &str) -> String {
    if let Some(addr) = session_key.strip_prefix("out:") {
        return addr.to_string();
    }
    let label = session_key.strip_prefix("in:").unwrap_or(session_key);
    match label.parse::<std::net::SocketAddr>() {
        Ok(sock) if !sock.ip().is_loopback() => format!("in:{}", sock.ip()),
        _ => format!("in:{label}"),
    }
}

/// See [`SOLO_RUN_LIMIT`]. Networks without seeds are run by one machine on
/// purpose and are exempt.
pub fn solo_run_over(
    has_seeds: bool,
    unconfirmed: u64,
    contact: bool,
    foreign_branch_seen: bool,
) -> bool {
    has_seeds && unconfirmed >= SOLO_RUN_LIMIT && (!contact || foreign_branch_seen)
}

impl NodeInner {
    fn our_height(&self) -> u64 {
        self.chain.tip_height().map(|h| h.0).unwrap_or(0)
    }

    /// After a frozen process (lid closed) every height heard before is old.
    pub(super) fn forget_peer_claims(&mut self) {
        self.forks.claims.clear();
        self.best_peer_height = 0;
        self.best_peer_seen = 0;
    }

    /// Forget everything learned about other chains. For a replaced chain.
    pub(super) fn reset_fork_state(&mut self) {
        self.forks.clear();
        self.dead_branch = None;
        self.clear_fork_hold();
        self.forget_peer_claims();
        self.behind_since = now_unix();
    }

    /// Remember the tip height a peer claims.
    ///
    /// A claim is believed until it proves empty. Mining waits for a peer that
    /// is ahead, so a height must not be believed forever without blocks
    /// (audit NF-H-03): each peer has its own clock, which only its own blocks
    /// reset. The single clock used in 2.0.2 was reset by every block of every
    /// honest peer, so on a live network it never ran out.
    pub(super) fn note_peer_claim(&mut self, key: &str, height: u64, now: u64) {
        let ours = self.our_height();
        let claims = &mut self.forks.claims;
        if claims.len() >= MAX_FORK_RECORDS && !claims.contains_key(key) {
            claims.retain(|_, c| now.saturating_sub(c.seen) <= PEER_HEIGHT_TTL_SECS);
            if claims.len() >= MAX_FORK_RECORDS {
                return;
            }
        }
        let claim = claims.entry(key.to_string()).or_insert(PeerClaim {
            height,
            seen: now,
            unbacked_since: 0,
        });
        if height <= ours {
            claim.unbacked_since = 0;
        } else if claim.unbacked_since == 0 {
            claim.unbacked_since = now;
        }
        claim.height = height;
        claim.seen = now;
        self.weigh_claims(now);
    }

    /// Blocks from this peer extended our chain: its height is not made up.
    pub(super) fn credit_peer(&mut self, key: &str, now: u64) {
        let ours = self.our_height();
        if let Some(claim) = self.forks.claims.get_mut(key) {
            claim.unbacked_since = if claim.height > ours { now } else { 0 };
        }
    }

    /// The last session with a peer ended. Its height goes too, as long as
    /// somebody else still tells us where the network is; otherwise it is kept
    /// until it expires, because a short interruption is no reason to start
    /// mining behind the network.
    pub(super) fn forget_claim_of(&mut self, key: &str, now: u64) {
        if self.sessions.all().iter().any(|s| peer_key(&s.key) == key) {
            return;
        }
        let others = self
            .forks
            .claims
            .iter()
            .any(|(k, c)| k != key && now.saturating_sub(c.seen) <= 3 * STATUS_TICK.as_secs());
        if others && self.forks.claims.remove(key).is_some() {
            self.weigh_claims(now);
        }
    }

    /// Work out the best believable height from what every peer claims.
    fn weigh_claims(&mut self, now: u64) {
        let ours = self.our_height();
        let was_behind = self.best_peer_height > ours
            && now.saturating_sub(self.best_peer_seen) <= PEER_HEIGHT_TTL_SECS;
        let tip_time = self
            .chain
            .headers
            .last()
            .map(|h| h.timestamp_unix)
            .unwrap_or(0);
        // On an old tip every peer that is ahead is believed: that node is
        // really behind, and mining there would fork it off.
        let tip_recent = tip_time > 0 && now.saturating_sub(tip_time) <= RECENT_TIP_SECS;
        let mut best = 0;
        let mut seen = 0;
        for (key, claim) in &self.forks.claims {
            if now.saturating_sub(claim.seen) > PEER_HEIGHT_TTL_SECS || self.forks.off_network(key)
            {
                continue;
            }
            let empty = tip_recent
                && claim.unbacked_since > 0
                && now.saturating_sub(claim.unbacked_since) > MAX_CATCHUP_WAIT_SECS;
            // Blocks we can never adopt are not something to wait for either;
            // whether to mine at all then is the dead-branch question.
            let lost =
                self.forks.discounted(key, claim.height, now) || self.forks.out_of_reach(key);
            let height = if empty || lost {
                claim.height.min(ours)
            } else {
                claim.height
            };
            best = best.max(height);
            seen = seen.max(claim.seen);
        }
        self.best_peer_height = best;
        self.best_peer_seen = self.best_peer_seen.max(seen);
        // The catch-up clock starts when we first *learn* we are behind, not
        // when the process started. A slow first handshake would otherwise
        // burn the whole window before anyone had spoken.
        if best > ours && !was_behind {
            self.behind_since = now;
        }
    }

    /// A peer reported this tip. If it is one of our blocks, everything up to
    /// it exists on another machine too, and there is no fork with this peer.
    pub(super) fn note_peer_tip(&mut self, key: &str, height: u64, tip: &str) -> bool {
        let shared = self
            .chain
            .hash_at(height)
            .is_some_and(|hash| hash.to_hex() == tip);
        // A peer without a single block reports the genesis hash. It is not on
        // a branch, it is at the start.
        if tip == self.chain.genesis_hash.to_hex() {
            return true;
        }
        if shared {
            self.confirmed_height = self.confirmed_height.max(height);
            self.forks.records.remove(key);
            if self.is_compiled_seed(key) && height + IBD_BEHIND >= self.our_height() {
                self.seed_agreed(now_unix());
            }
            // The peer whose blocks raised the question has come over to us.
            if self.fork_hold_by.as_deref() == Some(key) {
                self.clear_fork_hold();
            }
        }
        shared
    }

    /// A built-in seed is on our chain, up to its tip.
    pub(super) fn seed_agreed(&mut self, now: u64) {
        self.seed_agreed_at = now;
        if self.dead_branch.is_some_and(|d| !d.by_seed) {
            self.dead_branch = None;
            self.clear_fork_hold();
        }
    }

    pub(crate) fn on_dead_branch(&self) -> bool {
        self.dead_branch.is_some()
    }

    /// Blocks at our tip that no peer has shown to have.
    pub(crate) fn unconfirmed_blocks(&self) -> u64 {
        self.our_height().saturating_sub(self.confirmed_height)
    }

    /// This node has mined alone for so long that going on could make its
    /// branch impossible to leave. See [`SOLO_RUN_LIMIT`].
    ///
    /// Not triggered by peers that only claim a height: that alone must never
    /// stop a miner. It takes silence, or blocks of another branch.
    pub(super) fn solo_run_exhausted(&self, now: u64) -> bool {
        let contact = self.best_peer_seen > 0
            && now.saturating_sub(self.best_peer_seen) <= PEER_HEIGHT_TTL_SECS;
        solo_run_over(
            !self.network.seed_nodes().is_empty(),
            self.unconfirmed_blocks(),
            contact,
            self.forks.has_foreign_branch(now),
        )
    }

    /// Blocks that do not connect to our tip arrived from a peer that is
    /// ahead: stop extending the tip until the branches are compared.
    pub(super) fn hold_for_fork(&mut self, key: &str, now: u64) {
        self.forks.foreign_blocks_at = now;
        if self.forks.may_hold(key) && !self.stalled_on_fork.swap(true, Ordering::SeqCst) {
            self.fork_hold_since = now;
            self.fork_hold_by = Some(key.to_string());
        }
    }

    /// The question is answered, or our chain moved. A proven dead branch
    /// stays flagged for as long as we are on it.
    pub(super) fn clear_fork_hold(&mut self) {
        if let Some(dead) = self.dead_branch {
            if self.chain.hash_at(dead.first) == Some(dead.hash) {
                let gap = (self.our_height() + 1).saturating_sub(dead.first);
                self.stalled_on_fork.store(true, Ordering::SeqCst);
                self.fork_rewind.store(gap, Ordering::SeqCst);
                return;
            }
            self.dead_branch = None;
        }
        self.stalled_on_fork.store(false, Ordering::SeqCst);
        self.fork_rewind.store(0, Ordering::SeqCst);
        self.fork_hold_since = 0;
        self.fork_hold_by = None;
    }

    /// Whether an open fork question still pauses mining. An unanswered one
    /// does so for [`MAX_CATCHUP_WAIT_SECS`], a proven dead branch for good.
    pub(super) fn fork_holds_mining(&self, now: u64) -> bool {
        self.reorg_in_flight.load(Ordering::SeqCst)
            || self.dead_branch.is_some()
            || (self.stalled_on_fork.load(Ordering::SeqCst)
                && now.saturating_sub(self.fork_hold_since) <= MAX_CATCHUP_WAIT_SECS)
    }

    pub(super) fn settle_fork_check(
        &mut self,
        key: &str,
        label: &str,
        height: u64,
        outcome: ForkOutcome,
        now: u64,
    ) {
        let strikes = self.forks.finish(key, height, outcome, now);
        match outcome {
            ForkOutcome::Unresolved => {}
            ForkOutcome::Settled => self.clear_fork_hold(),
            ForkOutcome::Lighter { .. } => {
                // Two nodes racing for the same height look like this for a
                // few seconds, many times a day. Worth a line once it lasts.
                if strikes == 2 {
                    tracing::info!(
                        "peer {label} stays on a branch with less work than ours (height {height})"
                    );
                }
                // Ours won, so an earlier "dead branch" no longer holds.
                self.dead_branch = None;
                self.clear_fork_hold();
            }
            ForkOutcome::Invalid => self.clear_fork_hold(),
            ForkOutcome::TooDeep {
                heavier: false,
                first,
            } => {
                if strikes == 0 {
                    tracing::info!(
                        "peer {label} left our chain at block {first} and has less work; ignoring \
                         its branch"
                    );
                }
                self.clear_fork_hold();
            }
            ForkOutcome::TooDeep {
                heavier: true,
                first,
            } => {
                let by_seed = self.is_compiled_seed(key);
                let seed_agrees = self.seed_agreed_at > 0
                    && now.saturating_sub(self.seed_agreed_at) <= PEER_HEIGHT_TTL_SECS;
                if !dead_branch_is_ours(by_seed, seed_agrees) {
                    if strikes == 0 {
                        tracing::warn!(
                            "peer {label} has a heavier chain that left ours at block {first}, \
                             out of reach. The seeds are on ours; staying."
                        );
                    }
                    self.clear_fork_hold();
                } else if let Some(hash) = self.chain.hash_at(first) {
                    let known = self
                        .dead_branch
                        .is_some_and(|d| d.first == first && d.hash == hash);
                    self.dead_branch = Some(DeadBranch {
                        first,
                        hash,
                        by_seed,
                    });
                    self.clear_fork_hold();
                    if !known {
                        tracing::warn!(
                            "dead branch: {label} has a heavier chain that parts from ours at \
                             block {first}, {} blocks back. This node cannot switch by itself \
                             and does not mine here. Resync the chain; the wallet stays.",
                            self.fork_rewind.load(Ordering::SeqCst)
                        );
                    }
                }
            }
        }
        self.weigh_claims(now);
    }
}

// ------------------------------------------------------- reading blocks ---

/// Somewhere to read a peer's blocks from.
pub(super) trait BlockSource {
    /// Blocks from `from` on, at most `limit`. Empty: the peer has none there.
    fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>>;
}

/// A connection opened only for this comparison.
struct StreamSource<'a>(&'a mut TcpStream);

impl BlockSource for StreamSource<'_> {
    fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>> {
        nightfall_p2p::request_blocks(self.0, from, limit)
    }
}

/// Messages kept while a comparison reads the session. They are handled
/// afterwards instead of being lost.
const MAX_DEFERRED: usize = 256;

/// The live session itself. This is the only way to read the chain of a peer
/// that cannot be dialled.
struct SessionSource<'a> {
    reader: &'a mut BufReader<TcpStream>,
    sess: &'a SessionHandle,
    deferred: &'a mut VecDeque<PeerMsg>,
    deadline: Instant,
}

impl<'a> SessionSource<'a> {
    /// Waits out replies to requests already on their way, so that from here
    /// on every `Blocks` message answers the request just sent.
    fn open(
        reader: &'a mut BufReader<TcpStream>,
        sess: &'a SessionHandle,
        deferred: &'a mut VecDeque<PeerMsg>,
    ) -> std::io::Result<Self> {
        let mut source = Self {
            reader,
            sess,
            deferred,
            deadline: Instant::now() + INBOUND_CHECK_LIMIT,
        };
        source.read_until_pong()?;
        Ok(source)
    }

    /// Sends a ping and reads until its answer. Peers answer in order, so
    /// everything asked for before the ping has arrived by then.
    fn read_until_pong(&mut self) -> std::io::Result<Vec<Block>> {
        let mark: u64 = rand::random();
        self.sess.send(&PeerMsg::Ping { nonce: mark })?;
        let mut last = Vec::new();
        loop {
            if Instant::now() > self.deadline {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            match read_msg(self.reader)? {
                PeerMsg::Pong { nonce } if nonce == mark => return Ok(last),
                PeerMsg::Pong { .. } => {}
                PeerMsg::Ping { nonce } => self.sess.send(&PeerMsg::Pong { nonce })?,
                PeerMsg::Blocks { blocks } => last = blocks,
                other => {
                    if self.deferred.len() < MAX_DEFERRED {
                        self.deferred.push_back(other);
                    }
                }
            }
        }
    }
}

impl BlockSource for SessionSource<'_> {
    fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>> {
        let limit = limit.min(MAX_BLOCKS_PER_REQUEST);
        self.sess.send(&PeerMsg::GetBlocks {
            from_height: from,
            limit,
        })?;
        let blocks = self.read_until_pong()?;
        let in_order = blocks
            .iter()
            .enumerate()
            .all(|(i, b)| Some(b.header.height.0) == from.checked_add(i as u64));
        if blocks.len() > limit || !in_order {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "blocks do not answer the request",
            ));
        }
        Ok(blocks)
    }
}

// ------------------------------------------------------------ comparing ---

fn lock(state: &SharedState) -> anyhow::Result<std::sync::MutexGuard<'_, NodeInner>> {
    state
        .lock()
        .map_err(|_| anyhow::anyhow!("node state lock poisoned"))
}

/// First height at which the peer's chain differs from ours, or `None` when
/// the peer's tip is one of our blocks.
fn first_difference(
    state: &SharedState,
    source: &mut dyn BlockSource,
    peer_h: u64,
    peer_tip: &str,
) -> anyhow::Result<Option<u64>> {
    let our_h = {
        let g = lock(state)?;
        let Some(our_h) = g.chain.tip_height().map(|h| h.0) else {
            return Ok(None);
        };
        // Same-chain lag is not a fork, however far apart the tips are.
        if g.chain
            .hash_at(peer_h)
            .is_some_and(|hash| hash.to_hex() == peer_tip)
        {
            return Ok(None);
        }
        our_h
    };

    // A question the peer does not answer is not a mismatch. Keep it apart
    // from "no shared block", or a dropped connection reads as a dead branch.
    let failure: RefCell<Option<anyhow::Error>> = RefCell::new(None);
    let mut same_at = |height: u64| -> Option<bool> {
        if failure.borrow().is_some() {
            return None;
        }
        let ours = state
            .lock()
            .ok()
            .and_then(|g| g.chain.hash_at(height))
            .map(|hash| hash.to_hex());
        let Some(ours) = ours else {
            *failure.borrow_mut() = Some(anyhow::anyhow!("our chain moved below {height}"));
            return None;
        };
        if height == peer_h {
            return Some(ours == peer_tip);
        }
        match source.blocks(height, 1).map(|page| page.first().cloned()) {
            Ok(Some(b)) if b.header.height.0 == height => Some(ours == b.hash().to_hex()),
            Ok(_) => {
                *failure.borrow_mut() = Some(anyhow::anyhow!("peer did not send block {height}"));
                None
            }
            Err(e) => {
                *failure.borrow_mut() = Some(e.into());
                None
            }
        }
    };

    // Nearly every fork is inside the reorg window. Look there first; the
    // search over the whole chain costs about forty requests and only serves
    // to say how deep the split is.
    let mut found = ancestor_search_window(our_h, peer_h)
        .and_then(|(start, back)| highest_common_within(start, back, &mut same_at));
    if found.is_none() {
        let start = our_h.min(peer_h);
        found = highest_common_within(start, start, &mut same_at);
    }
    if let Some(e) = failure.into_inner() {
        return Err(e);
    }
    Ok(match found {
        None => Some(0),
        Some(ancestor) => match shorter_peer_action(peer_h, ancestor) {
            ShorterPeerAction::PushFrom(_) => None,
            ShorterPeerAction::EvaluateFrom(first) => Some(first),
        },
    })
}

/// Compare the peer's chain with ours and switch if it is valid and heavier.
pub(super) fn judge_fork(
    state: &SharedState,
    source: &mut dyn BlockSource,
    peer_h: u64,
    peer_tip: &str,
    label: &str,
    limit: Duration,
    shutdown: &Shutdown,
) -> anyhow::Result<ForkOutcome> {
    let deadline = Instant::now() + limit;
    let Some(first) = first_difference(state, source, peer_h, peer_tip)? else {
        return Ok(ForkOutcome::Settled);
    };

    let (parent, our_work, our_len, can_rewind, params, min_difficulty) = {
        let g = lock(state)?;
        let parent = match first.checked_sub(1) {
            None => g.chain.genesis_hash,
            Some(ancestor) => match g.chain.hash_at(ancestor) {
                Some(hash) => hash,
                None => return Ok(ForkOutcome::Unresolved),
            },
        };
        let ours = g.chain.headers.get(first as usize..).unwrap_or(&[]);
        let work: u128 = ours.iter().map(|h| h.work()).sum();
        // Rewinding needs the undo records and, on a pruned node, the bodies.
        let can_rewind = first > 0
            && ours.len() <= MAX_REORG_DEPTH
            && g.chain.rewound_work(ours.len()).is_some()
            && !(g.chain.is_pruned() && first - 1 < g.chain.first_height);
        (
            parent,
            work,
            ours.len(),
            can_rewind,
            g.chain.pow_params(),
            g.network.min_difficulty(),
        )
    };

    // Most peers on an old branch are far lighter. Do not read thousands of
    // blocks to learn that; and read no more than it takes to beat a branch as
    // long as ours.
    let mut cap = reorg_fetch_cap(peer_h, first);
    if !can_rewind {
        if clearly_lighter(source, first, peer_h, our_work)? {
            return Ok(ForkOutcome::TooDeep {
                first,
                heavier: false,
            });
        }
        cap = cap.min(our_len.saturating_add(ENOUGH_SUFFIX));
    }

    let now = now_unix();
    let mut suffix: Vec<Block> = Vec::new();
    let mut headers: Vec<BlockHeader> = Vec::new();
    let mut work = 0u128;
    let mut bytes = 0usize;
    let mut prev = parent;
    let mut next = first;
    'fetch: while headers.len() < cap {
        if shutdown.is_requested() || Instant::now() > deadline {
            return Ok(ForkOutcome::Unresolved);
        }
        let page = source.blocks(next, MAX_BLOCKS_PER_REQUEST)?;
        let received = page.len();
        for block in page {
            if block.header.height.0 != next || block.header.prev_hash != prev {
                // The peer changed chains between two pages.
                break 'fetch;
            }
            if block.header.difficulty < min_difficulty {
                return Ok(ForkOutcome::Invalid);
            }
            // Not valid here yet, but it may be in a minute. Judge the blocks
            // before it: refusing the whole branch, as until 2.0.2, shut a
            // node with a slow clock out for ten minutes at a time.
            if block.header.timestamp_unix > now.saturating_add(MAX_FUTURE_DRIFT_SECS) {
                break 'fetch;
            }
            prev = block.hash();
            work = work.saturating_add(block.work());
            headers.push(block.header.clone());
            if can_rewind {
                bytes = bytes.saturating_add(approx_wire_bytes(&block));
                suffix.push(block);
            }
            let Some(after) = next_fetch_height(next) else {
                break 'fetch;
            };
            next = after;
        }
        if !continue_fetch_after_page(received, next, peer_h) || bytes > MAX_SUFFIX_BYTES {
            break;
        }
        if work > our_work && (!can_rewind || suffix.len() >= ENOUGH_SUFFIX) {
            break;
        }
    }

    let Some(last) = headers.last() else {
        return Ok(ForkOutcome::Unresolved);
    };
    if work <= our_work {
        if !can_rewind {
            return Ok(ForkOutcome::TooDeep {
                first,
                heavier: false,
            });
        }
        // Difficulty can at most double against its average, so half the
        // missing work counted in blocks is a safe lower bound.
        let blocks = (our_work - work) / (u128::from(last.difficulty.max(1)) * 2);
        return Ok(ForkOutcome::Lighter {
            first,
            blocks_to_win: u64::try_from(blocks).unwrap_or(u64::MAX).max(1),
        });
    }
    if !can_rewind {
        return Ok(if sampled_pow_holds(&headers, params) {
            ForkOutcome::TooDeep {
                first,
                heavier: true,
            }
        } else {
            ForkOutcome::Invalid
        });
    }
    if our_len == 0 {
        // Nothing to rewind: plain catch-up.
        let mut g = lock(state)?;
        let applied = g.chain.try_ingest_blocks(suffix, now_unix()).unwrap_or(0);
        if applied == 0 {
            return Ok(ForkOutcome::Unresolved);
        }
        g.bump_tip();
        let _ = g.persist();
        tracing::info!("synced +{applied} blocks from {label}");
        return Ok(ForkOutcome::Settled);
    }
    switch_to(state, suffix, first, parent, label, deadline, shutdown)
}

/// Estimate the work of the peer's branch from blocks spread evenly over it.
///
/// Only used to give up early. A peer that lies here either saves us the
/// download or causes one; neither changes what we believe about our chain.
fn clearly_lighter(
    source: &mut dyn BlockSource,
    first: u64,
    peer_h: u64,
    our_work: u128,
) -> std::io::Result<bool> {
    let len = peer_h.saturating_sub(first).saturating_add(1);
    if len <= MAX_BLOCKS_PER_REQUEST as u64 * 2 {
        return Ok(false);
    }
    let mut sum = 0u128;
    for i in 0..ESTIMATE_SAMPLES {
        let height = first + (len - 1) / (ESTIMATE_SAMPLES - 1) * i;
        match source.blocks(height, 1)?.first() {
            Some(block) => sum = sum.saturating_add(block.work()),
            None => return Err(std::io::ErrorKind::UnexpectedEof.into()),
        }
    }
    let estimate = (sum / u128::from(ESTIMATE_SAMPLES)).saturating_mul(u128::from(len));
    Ok(estimate < our_work / 4 * 3)
}

/// Validate a heavier branch starting at `first` and replace ours with it.
fn switch_to(
    state: &SharedState,
    suffix: Vec<Block>,
    first: u64,
    parent: Hash256,
    label: &str,
    deadline: Instant,
    shutdown: &Shutdown,
) -> anyhow::Result<ForkOutcome> {
    // The branch is already here, so the one slot for reorgs is held for the
    // verification only. Until 2.0.2 it was held during the download too, and
    // a peer that sent its blocks slowly blocked every other reorg.
    let guard = Arc::clone(&lock(state)?.reorg_in_flight);
    let _flight = loop {
        if let Some(flight) = ReorgFlight::begin(&guard) {
            break flight;
        }
        if shutdown.is_requested() || Instant::now() > deadline {
            return Ok(ForkOutcome::Unresolved);
        }
        thread::sleep(Duration::from_millis(100));
    };

    let _frozen = TipFreeze::begin(&lock(state)?.tip_frozen);

    // The tip can still have moved just before the freeze. Try again on the new
    // one instead of downloading everything again.
    let ancestor = first.saturating_sub(1);
    for _ in 0..3 {
        let trial = {
            let g = lock(state)?;
            if g.chain.hash_at(ancestor) != Some(parent) {
                return Ok(ForkOutcome::Unresolved);
            }
            match g.chain.prepare_suffix_trial(ancestor) {
                Ok(trial) => trial,
                Err(e) => {
                    tracing::debug!("{label}: reorg not prepared: {e}");
                    return Ok(ForkOutcome::Unresolved);
                }
            }
        };
        match Chain::finish_suffix(trial, suffix.clone(), now_unix()) {
            Ok(Some(reorg)) => {
                let mut g = lock(state)?;
                if g.adopt_branch(reorg) {
                    tracing::info!(
                        "reorged to heavier chain from {label} — now {} blocks, work {}",
                        g.chain.block_count(),
                        g.chain.total_work
                    );
                    return Ok(ForkOutcome::Settled);
                }
                tracing::debug!("{label}: our chain moved on during the reorg");
            }
            Ok(None) => {
                return Ok(ForkOutcome::Lighter {
                    first,
                    blocks_to_win: 1,
                })
            }
            Err(e) => {
                tracing::warn!("peer {label} offered an invalid chain: {e}");
                return Ok(ForkOutcome::Invalid);
            }
        }
    }
    Ok(ForkOutcome::Unresolved)
}

/// Keeps our tip where it is while a heavier branch is verified.
///
/// A result is only good for the tip it was computed against. Verifying a few
/// hundred blocks takes longer than one block interval, so new blocks on the
/// branch we are about to leave made the work useless again and again. They are
/// ignored meanwhile. If the branch turns out to be invalid nothing is lost:
/// the next status message fetches them.
struct TipFreeze(Arc<AtomicBool>);

impl TipFreeze {
    fn begin(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(Arc::clone(flag))
    }
}

impl Drop for TipFreeze {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Check the proof of work of a few blocks picked in proportion to the work
/// they claim. A branch with half its work made up passes once in 65,000
/// tries; one with a single huge claim fails at once.
fn sampled_pow_holds(headers: &[BlockHeader], params: nightfall_types::PowParams) -> bool {
    let total: u128 = headers.iter().map(|h| u128::from(h.difficulty)).sum();
    if total == 0 {
        return false;
    }
    let mut picks: Vec<u128> = (0..DEEP_POW_SAMPLES)
        .map(|_| rand::random::<u128>() % total)
        .collect();
    picks.sort_unstable();
    let mut picks = picks.into_iter().peekable();
    let mut passed = 0u128;
    for header in headers {
        passed += u128::from(header.difficulty);
        let mut picked = false;
        while picks.next_if(|p| *p < passed).is_some() {
            picked = true;
        }
        if picked && !nightfall_crypto::meets_difficulty(header.pow_hash(params), header.difficulty)
        {
            return false;
        }
    }
    true
}

// -------------------------------------------------------------- running ---

/// Compare chains with a live peer whose tip is not one of our blocks.
///
/// Returns at once when the peer was compared recently. A peer we dialled is
/// read over a second connection, on its own thread. Any other peer is read
/// over the session it opened; the caller's read loop waits meanwhile.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_fork(
    state: &SharedState,
    sess: &SessionHandle,
    reader: &mut BufReader<TcpStream>,
    deferred: &mut VecDeque<PeerMsg>,
    peer_h: u64,
    peer_tip: &str,
    shutdown: &Arc<Shutdown>,
    workers: &Arc<Workers>,
) {
    if shutdown.is_requested() {
        return;
    }
    let key = peer_key(&sess.key);
    let label = sess
        .key
        .split_once(':')
        .map(|(_, addr)| addr.to_string())
        .unwrap_or_else(|| sess.key.clone());
    let in_session = {
        let Ok(mut g) = state.lock() else { return };
        let g = &mut *g;
        g.forks.begin(
            &mut g.last_reorg_fetch,
            &key,
            sess.outbound,
            peer_h,
            now_unix(),
        )
    };
    let Some(in_session) = in_session else { return };
    tracing::debug!("peer {label} is on another chain at height {peer_h} — comparing");

    if in_session {
        let outcome = SessionSource::open(reader, sess, deferred)
            .map_err(anyhow::Error::from)
            .and_then(|mut source| {
                judge_fork(
                    state,
                    &mut source,
                    peer_h,
                    peer_tip,
                    &label,
                    INBOUND_CHECK_LIMIT,
                    shutdown,
                )
            });
        report(state, &key, &label, peer_h, outcome);
        return;
    }

    let st = Arc::clone(state);
    let stop = Arc::clone(shutdown);
    workers.spawn(move || {
        let outcome = compare_over_new_connection(&st, &label, &stop);
        report(&st, &key, &label, peer_h, outcome);
    });
}

fn report(
    state: &SharedState,
    key: &str,
    label: &str,
    peer_h: u64,
    outcome: anyhow::Result<ForkOutcome>,
) {
    let outcome = outcome.unwrap_or_else(|e| {
        tracing::debug!("comparing chains with {label}: {e}");
        ForkOutcome::Unresolved
    });
    tracing::debug!("compared chains with {label}: {outcome:?}");
    if let Ok(mut g) = state.lock() {
        g.settle_fork_check(key, label, peer_h, outcome, now_unix());
    }
}

/// Dial a peer and compare chains with it.
fn compare_over_new_connection(
    state: &SharedState,
    addr: &str,
    shutdown: &Arc<Shutdown>,
) -> anyhow::Result<ForkOutcome> {
    if shutdown.is_requested() {
        return Ok(ForkOutcome::Unresolved);
    }
    let proxy = state.lock().ok().and_then(|g| g.proxy.clone());
    let (mut stream, used_tor) = connect_peer_via(addr, 15_000, proxy.as_ref())?;
    let _pending_socket = shutdown.track_socket(&stream)?;
    // Connect is 15s. Pages of 128 blocks over Tor need the live-session
    // budget or a mid-chain fetch dies and looks like "sync is stuck".
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));

    let (network, genesis, our_h, tip, port, our_pruned, our_first) = {
        let g = lock(state)?;
        g.last_tor_ok.store(used_tor, Ordering::Relaxed);
        (
            g.network,
            g.chain.genesis_hash,
            g.our_height(),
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
    {
        let mut g = lock(state)?;
        g.mark_confirmed(addr.to_string());
        // Who can still answer for the whole chain, recorded the moment they
        // say so rather than discovered by an empty reply later.
        if intro.is_archive() {
            g.archive_peers.insert(addr.to_string());
        } else {
            g.archive_peers.remove(addr);
        }
        g.note_peer_claim(addr, intro.height, now_unix());
        g.note_peer_tip(addr, intro.height, &intro.tip);
    }

    let outcome = judge_fork(
        state,
        &mut StreamSource(&mut stream),
        intro.height,
        &intro.tip,
        addr,
        OUTBOUND_CHECK_LIMIT,
        shutdown,
    )?;

    // Ours is at least as heavy and the peer may not know: it may be unable
    // to dial us, and before 2.0.3 it never asks over a connection we opened.
    // Send our branch from where the two part; the peer judges it by the
    // usual rules.
    if let ForkOutcome::Lighter { first, .. } = outcome {
        push_blocks_to(state, &mut stream, first, addr);
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
