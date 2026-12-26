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
use nightfall_consensus::{BlockHeader, CompactHeader, MAX_REORG_DEPTH};
use nightfall_types::{Hash256, DIFFICULTY_WINDOW, MAX_FUTURE_DRIFT_SECS, PROTOCOL_VERSION};
use std::cell::RefCell;

/// Fork comparisons running at once on connections strangers opened to us, at
/// most one per address. Peers we dialled ourselves are not counted, so
/// inbound peers can never use up the room a comparison with a seed needs.
const MAX_INBOUND_CHECKS: usize = 8;
/// Longest a comparison may take on a connection we opened, and on one a
/// stranger opened.
const OUTBOUND_CHECK_LIMIT: Duration = Duration::from_secs(600);
const INBOUND_CHECK_LIMIT: Duration = Duration::from_secs(120);
/// A stranger is not compared again for this many times as long as its last
/// comparison took. Whoever answers slowly may use a slot a fifth of the time.
const INBOUND_REST_FACTOR: u64 = 4;
/// A comparison that has not ended this long after its limit no longer counts
/// as running: its thread is stuck in a write, or gone.
const CHECK_OVERDUE_SECS: u64 = 300;
/// Once a branch is heavier than ours and at least this long, the rest of it
/// is ordinary catch-up and does not have to be held in memory first.
const ENOUGH_SUFFIX: usize = 2_048;
/// Memory for downloaded branches: one of them, all that strangers' sessions
/// brought in, and all together. The smallest seed has about 700 MiB to spare,
/// and one branch may exist twice while it is verified. 24 MiB are some 10,000
/// ordinary blocks or 30 completely full ones.
const MAX_BRANCH_BYTES: usize = 24 << 20;
const MAX_INBOUND_BRANCH_BYTES: usize = 24 << 20;
const MAX_ALL_BRANCH_BYTES: usize = 64 << 20;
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
/// Waiting time a peer gets back for every message of blocks that extended our
/// chain, and how many idle seconds give back one.
const PATIENCE_PER_DELIVERY_SECS: u64 = 60;
const PATIENCE_REFILL: u64 = 60;
/// Strangers that never delivered a block share this account in
/// [`ForkBook::patience`]: a new address must not buy new waiting time.
const STRANGERS: &str = "in:*";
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
    /// Our chain now contains blocks we got from the peer.
    Settled,
    /// The peer's tip turned out to be one of our blocks. Nothing changed.
    SameChain,
    /// The peer's branch, which starts at `first`, does not have more work
    /// than ours. It needs at least `blocks_to_win` more blocks before that
    /// can change.
    Lighter { first: u64, blocks_to_win: u64 },
    /// Heavier on paper, but it breaks a rule.
    Invalid,
    /// The branches part further back than this node may rewind.
    TooDeep { first: u64, heavier: bool },
    /// No answer: connection lost, peer moved on, another reorg running, or
    /// more blocks than we are ready to hold.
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
    /// The same, for the time the comparison took. Nothing shortens this one.
    rest_until: u64,
    /// The peer has shown a tip of our chain since. Anybody can: it costs no
    /// work. So the peer is treated like any other again, but a branch that
    /// failed is not forgiven by it.
    rejoined: bool,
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

    /// The comparison itself went wrong, or the branch broke a rule. Such an
    /// answer costs the peer nothing, unlike a branch with real work.
    fn failed(&self) -> bool {
        matches!(self.outcome, ForkOutcome::Invalid | ForkOutcome::Unresolved)
    }
}

struct PeerClaim {
    height: u64,
    seen: u64,
}

/// How long a peer has kept us from mining without being of use: with a height
/// it did not back with blocks, or with blocks that do not connect.
///
/// Survives a reconnect. Only blocks that extend our chain give time back, and
/// idle time does, slowly. The peer's own word does not: repeating our height
/// or our tip proves nothing.
#[derive(Default)]
struct Patience {
    spent: u64,
    /// Since when the current state lasts; moved along while `waiting`.
    at: u64,
    waiting: bool,
}

impl Patience {
    fn tick(&mut self, waiting: bool, now: u64) {
        let passed = now.saturating_sub(self.at);
        if self.waiting {
            // Nobody was looking for longer than a claim is good for: that
            // was an outage, not the peer.
            let held = passed.min(PEER_HEIGHT_TTL_SECS);
            self.spent = (self.spent + held).min(MAX_CATCHUP_WAIT_SECS + 1);
        } else if waiting {
            self.spent = self.spent.saturating_sub(passed / PATIENCE_REFILL);
        }
        if self.waiting || waiting {
            self.at = self.at.max(now);
        }
        self.waiting = waiting;
    }

    fn used_up(&self) -> bool {
        self.spent > MAX_CATCHUP_WAIT_SECS
    }

    /// Nothing worth remembering.
    fn is_blank(&self, now: u64) -> bool {
        !self.waiting && self.spent <= now.saturating_sub(self.at) / PATIENCE_REFILL
    }
}

/// A comparison in progress.
struct Running {
    outbound: bool,
    since: u64,
}

/// Bytes held by downloaded branches, shared by all comparisons of a node.
#[derive(Default)]
struct BranchMemory {
    inbound: usize,
    all: usize,
}

/// One comparison's part of [`BranchMemory`], given back when it ends.
struct BranchShare {
    memory: Arc<Mutex<BranchMemory>>,
    inbound: bool,
    held: usize,
}

impl BranchShare {
    fn grow(&mut self, bytes: usize) -> bool {
        let mut all = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        if self.held.saturating_add(bytes) > MAX_BRANCH_BYTES
            || all.all.saturating_add(bytes) > MAX_ALL_BRANCH_BYTES
            || (self.inbound && all.inbound.saturating_add(bytes) > MAX_INBOUND_BRANCH_BYTES)
        {
            return false;
        }
        all.all += bytes;
        if self.inbound {
            all.inbound += bytes;
        }
        self.held += bytes;
        true
    }
}

impl Drop for BranchShare {
    fn drop(&mut self) {
        let mut all = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        all.all = all.all.saturating_sub(self.held);
        if self.inbound {
            all.inbound = all.inbound.saturating_sub(self.held);
        }
    }
}

/// Per-peer memory of chain comparisons and height claims.
///
/// Peers are keyed by the address we dial, or by IP for connections they
/// opened, so reconnecting does not start from a clean slate.
#[derive(Default)]
pub(super) struct ForkBook {
    records: HashMap<String, ForkRecord>,
    claims: HashMap<String, PeerClaim>,
    patience: HashMap<String, Patience>,
    running: HashMap<String, Running>,
    memory: Arc<Mutex<BranchMemory>>,
    /// When a peer last sent blocks that do not connect to our tip.
    foreign_blocks_at: u64,
}

impl ForkBook {
    fn clear(&mut self) {
        self.records.clear();
        self.claims.clear();
        self.patience.clear();
        self.foreign_blocks_at = 0;
    }

    /// The account a peer's waiting time is charged to.
    fn account<'a>(&self, key: &'a str) -> &'a str {
        if key.starts_with("in:") && !self.patience.contains_key(key) {
            STRANGERS
        } else {
            key
        }
    }

    fn patience_left(&self, key: &str) -> bool {
        !self
            .patience
            .get(self.account(key))
            .is_some_and(Patience::used_up)
    }

    /// `account` in the table, if there is room for it.
    fn patience_mut(&mut self, account: &str, now: u64) -> Option<&mut Patience> {
        if !self.patience.contains_key(account) {
            if self.patience.len() >= MAX_FORK_RECORDS && account != STRANGERS {
                self.patience.retain(|_, p| !p.is_blank(now));
                if self.patience.len() >= MAX_FORK_RECORDS {
                    return None;
                }
            }
            let blank = Patience {
                at: now,
                ..Patience::default()
            };
            self.patience.insert(account.to_string(), blank);
        }
        self.patience.get_mut(account)
    }

    /// Bring every account up to date: those in `waiting` are holding us now.
    fn charge(&mut self, waiting: &HashSet<String>, now: u64) {
        for account in waiting {
            self.patience_mut(account, now);
        }
        for (account, patience) in &mut self.patience {
            patience.tick(waiting.contains(account), now);
        }
    }

    /// The peer showed a tip of our chain.
    fn rejoined(&mut self, key: &str) {
        if let Some(record) = self.records.get_mut(key) {
            record.rejoined = true;
        }
    }

    /// The peer's branch was compared and lost. Its height is no reason to
    /// wait, and its blocks are not worth asking for, until it may have
    /// overtaken us or the answer has aged.
    pub(super) fn discounted(&self, key: &str, height: u64, now: u64) -> bool {
        self.records.get(key).is_some_and(|r| {
            now < r.until
                && !r.rejoined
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
            .is_some_and(|r| !r.rejoined && matches!(r.outcome, ForkOutcome::TooDeep { .. }))
    }

    /// The peer is on a branch the network left. Hearing from it is not
    /// hearing from the network.
    fn off_network(&self, key: &str) -> bool {
        self.records.get(key).is_some_and(|r| {
            !r.rejoined
                && matches!(
                    r.outcome,
                    ForkOutcome::Invalid | ForkOutcome::TooDeep { heavier: false, .. }
                )
        })
    }

    /// Whether blocks from this peer that do not connect may pause mining.
    /// Not when comparing with it keeps failing, not while its last branch was
    /// invalid and is not looked at again, and not when it has already made us
    /// wait for too long: sending unconnected blocks must not be a way to stop
    /// a miner.
    fn may_hold(&self, key: &str, now: u64) -> bool {
        let failing = self.records.get(key).is_some_and(|r| match r.outcome {
            ForkOutcome::Unresolved => r.strikes + 1 >= UNRESOLVED_LIMIT,
            ForkOutcome::Invalid => now < r.until,
            _ => false,
        });
        !failing && self.patience_left(key)
    }

    /// Some peer has delivered blocks of a branch other than ours.
    fn has_foreign_branch(&self, now: u64) -> bool {
        now.saturating_sub(self.foreign_blocks_at) < RECORD_TTL_SECS
            || self
                .records
                .values()
                .any(|r| !r.rejoined && r.outcome != ForkOutcome::Unresolved)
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
        self.running.retain(|_, r| {
            let limit = if r.outbound {
                OUTBOUND_CHECK_LIMIT
            } else {
                INBOUND_CHECK_LIMIT
            };
            now.saturating_sub(r.since) <= limit.as_secs() + CHECK_OVERDUE_SECS
        });
        if self.running.contains_key(key) {
            return None;
        }
        if !outbound && self.running.values().filter(|r| !r.outbound).count() >= MAX_INBOUND_CHECKS
        {
            return None;
        }
        self.records
            .retain(|_, r| now.saturating_sub(r.until) < RECORD_TTL_SECS);
        let record = self.records.get(key);
        if let Some(r) = record {
            if now < r.rest_until {
                return None;
            }
            if r.rejoined && !r.failed() {
                // It left that branch. What it is on now is a new question.
            } else if r.may_have_overtaken(height) {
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
        let retry_in_session = record.is_some_and(|r| {
            r.outcome == ForkOutcome::Unresolved && r.strikes % 2 == 0 && !r.rejoined
        });
        if !claim_reorg_fetch_slot(slots, key, now) {
            return None;
        }
        let run = Running {
            outbound,
            since: now,
        };
        self.running.insert(key.to_string(), run);
        Some(!outbound || retry_in_session)
    }

    /// Record an answer. Returns how many like it came directly before.
    pub(super) fn finish(&mut self, key: &str, height: u64, outcome: ForkOutcome, now: u64) -> u32 {
        let took = match self.running.remove(key) {
            Some(run) if !run.outbound => now.saturating_sub(run.since),
            _ => 0,
        };
        let rest_until = now.saturating_add(took.saturating_mul(INBOUND_REST_FACTOR));
        match outcome {
            ForkOutcome::Settled => {
                self.records.remove(key);
                return 0;
            }
            ForkOutcome::SameChain => {
                self.rejoined(key);
                if let Some(record) = self.records.get_mut(key) {
                    record.rest_until = rest_until;
                }
                return 0;
            }
            _ => {}
        }
        let strikes = match self.records.get(key) {
            Some(r)
                if std::mem::discriminant(&r.outcome) == std::mem::discriminant(&outcome)
                    && (!r.rejoined || r.failed()) =>
            {
                r.strikes.saturating_add(1)
            }
            _ => 0,
        };
        let doubled = |base: u64, cap: u64| (base << strikes.min(8)).min(cap);
        let wait = match outcome {
            ForkOutcome::Settled | ForkOutcome::SameChain => 0,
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
                until: now.saturating_add(wait).max(rest_until),
                rest_until,
                rejoined: false,
            },
        );
        strikes
    }
}

/// A fork this node cannot leave by itself, proven by a heavier branch that
/// parts from ours below what we can rewind.
#[derive(Clone, Debug)]
pub(super) struct DeadBranch {
    /// Our first block the heavier branch does not have.
    first: u64,
    hash: Hash256,
    /// The peer that showed it.
    by: String,
    /// That peer is a built-in seed.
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
/// so a new source port is not a new peer; for IPv6 the /64, because that is
/// what one customer gets. Loopback keeps the port, because several nodes on
/// one machine are several peers.
pub(super) fn peer_key(session_key: &str) -> String {
    if let Some(addr) = session_key.strip_prefix("out:") {
        return addr.to_string();
    }
    let label = session_key.strip_prefix("in:").unwrap_or(session_key);
    match label.parse::<std::net::SocketAddr>() {
        Ok(sock) if !sock.ip().is_loopback() => match sock.ip().to_canonical() {
            std::net::IpAddr::V4(ip) => format!("in:{ip}"),
            std::net::IpAddr::V6(ip) => {
                let net = std::net::Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64);
                format!("in:{net}/64")
            }
        },
        _ => format!("in:{label}"),
    }
}

/// Where the count behind [`SOLO_RUN_LIMIT`] is kept while the node is off.
///
/// A file of its own: the chain files do not change, and a version that does
/// not know it leaves it alone.
const CONFIRMED_FILE: &str = "confirmed-tip.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct ConfirmedTip {
    /// Highest block of ours that a peer was seen to have.
    height: u64,
    hash: String,
    /// Our tip at that time. What an older version added since is not counted.
    tip_height: u64,
}

/// The last block of `chain` known to exist elsewhere.
///
/// Without a file, with one that cannot be read, or one about another chain,
/// that is the tip: the count starts at zero, as it does on a new node.
pub(super) fn load_confirmed(datadir: &std::path::Path, chain: &Chain) -> u64 {
    let tip = chain.tip_height().map_or(0, |h| h.0);
    let path = datadir.join(CONFIRMED_FILE);
    if !fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 1_024) {
        return tip;
    }
    let saved = fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<ConfirmedTip>(&raw).ok());
    let Some(saved) = saved else {
        tracing::warn!("{} is not readable; ignoring it", path.display());
        return tip;
    };
    if chain
        .hash_at(saved.height)
        .is_none_or(|hash| hash.to_hex() != saved.hash)
    {
        return tip;
    }
    let alone = saved.tip_height.min(tip).saturating_sub(saved.height);
    tip.saturating_sub(alone)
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
        self.forks.charge(&HashSet::new(), now_unix());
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
    /// (audit NF-H-03): each peer has its own account, see [`Patience`]. The
    /// single clock used in 2.0.2 was reset by every block of every honest
    /// peer, so on a live network it never ran out.
    pub(super) fn note_peer_claim(&mut self, key: &str, height: u64, now: u64) {
        let claims = &mut self.forks.claims;
        if claims.len() >= MAX_FORK_RECORDS && !claims.contains_key(key) {
            claims.retain(|_, c| now.saturating_sub(c.seen) <= PEER_HEIGHT_TTL_SECS);
            if claims.len() >= MAX_FORK_RECORDS {
                return;
            }
        }
        claims.insert(key.to_string(), PeerClaim { height, seen: now });
        self.weigh_claims(now);
    }

    /// Blocks from this peer extended our chain. That buys it some more
    /// waiting time, not a clean slate: passing on one real block now and then
    /// must not make up for a height that is made up.
    pub(super) fn credit_peer(&mut self, key: &str, now: u64) {
        if let Some(patience) = self.forks.patience_mut(key, now) {
            patience.spent = patience.spent.saturating_sub(PATIENCE_PER_DELIVERY_SECS);
        }
    }

    /// Charge the peers we are waiting for. Returns whether waiting is limited
    /// at all, which it is while our tip is recent.
    pub(super) fn charge_waiting(&mut self, now: u64) -> bool {
        let ours = self.our_height();
        let tip_time = self
            .chain
            .headers
            .last()
            .map(|h| h.timestamp_unix)
            .unwrap_or(0);
        // On an old tip every peer that is ahead is believed: that node is
        // really behind, and mining there would fork it off.
        let tip_recent = tip_time > 0 && now.saturating_sub(tip_time) <= RECENT_TIP_SECS;
        let mut waiting: HashSet<String> = HashSet::new();
        if tip_recent {
            for (key, claim) in &self.forks.claims {
                if claim.height > ours && self.claim_counts(key, claim, now) {
                    waiting.insert(self.forks.account(key).to_string());
                }
            }
        }
        if let Some(key) = &self.fork_hold_by {
            waiting.insert(self.forks.account(key).to_string());
        }
        self.forks.charge(&waiting, now);
        tip_recent
    }

    /// Whether a claim is current and not from a chain we compared and will
    /// not adopt. Blocks we can never adopt are not something to wait for;
    /// whether to mine at all then is the dead-branch question.
    fn claim_counts(&self, key: &str, claim: &PeerClaim, now: u64) -> bool {
        now.saturating_sub(claim.seen) <= PEER_HEIGHT_TTL_SECS
            && !self.forks.off_network(key)
            && !self.forks.discounted(key, claim.height, now)
            && !self.forks.out_of_reach(key)
    }

    /// The last session with a peer ended. Its height goes too, as long as
    /// somebody else still tells us where the network is; otherwise it is kept
    /// until it expires, because a short interruption is no reason to start
    /// mining behind the network.
    pub(super) fn forget_claim_of(&mut self, key: &str, now: u64) {
        if self.sessions.all().iter().any(|s| peer_key(&s.key) == key) {
            return;
        }
        // Nobody left to answer the question it raised.
        if self.fork_hold_by.as_deref() == Some(key) && !self.forks.running.contains_key(key) {
            self.clear_fork_hold();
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
        let limited = self.charge_waiting(now);
        let mut best = 0;
        let mut seen = 0;
        for (key, claim) in &self.forks.claims {
            if now.saturating_sub(claim.seen) > PEER_HEIGHT_TTL_SECS || self.forks.off_network(key)
            {
                continue;
            }
            let believed =
                self.claim_counts(key, claim, now) && (!limited || self.forks.patience_left(key));
            let height = if believed {
                claim.height
            } else {
                claim.height.min(ours)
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
            self.forks.rejoined(key);
            if self.is_compiled_seed(key) && height + IBD_BEHIND >= self.our_height() {
                self.seed_agreed(now_unix());
            }
            // Whoever showed us the heavier branch is on ours now.
            if self
                .dead_branch
                .as_ref()
                .is_some_and(|d| d.by == key && height >= d.first)
            {
                self.dead_branch = None;
                self.clear_fork_hold();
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
        if self.dead_branch.as_ref().is_some_and(|d| !d.by_seed) {
            self.dead_branch = None;
            self.clear_fork_hold();
        }
    }

    /// `key` was compared again and has less work than we do. That lifts the
    /// verdict if it comes from the peer that caused it, or from a built-in
    /// seed. Any other peer only says something about itself: a neighbour on
    /// the same dead branch loses a one-block race every few minutes.
    fn lift_dead_branch(&mut self, key: &str) {
        let by_seed = self.is_compiled_seed(key);
        if self
            .dead_branch
            .as_ref()
            .is_some_and(|d| d.by == key || (by_seed && !d.by_seed))
        {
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

    /// Keep the count across a restart. Called after the chain was saved.
    pub(super) fn save_confirmed(&mut self) {
        let unconfirmed = self.unconfirmed_blocks();
        if unconfirmed == self.saved_unconfirmed {
            return;
        }
        let Some(hash) = self.chain.hash_at(self.confirmed_height) else {
            return;
        };
        let state = ConfirmedTip {
            height: self.confirmed_height,
            hash: hash.to_hex(),
            tip_height: self.our_height(),
        };
        let path = self.store.dir.join(CONFIRMED_FILE);
        let tmp = path.with_extension("json.tmp");
        let written = serde_json::to_vec(&state)
            .map_err(std::io::Error::from)
            .and_then(|json| fs::write(&tmp, json))
            .and_then(|()| fs::rename(&tmp, &path));
        match written {
            Ok(()) => self.saved_unconfirmed = unconfirmed,
            Err(e) => tracing::debug!("{}: {e}", path.display()),
        }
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
        if self.forks.may_hold(key, now) && !self.fork_question_open(now) {
            self.stalled_on_fork.store(true, Ordering::SeqCst);
            self.fork_hold_since = now;
            self.fork_hold_by = Some(key.to_string());
            self.charge_waiting(now);
        }
    }

    /// The question `key` raised is answered. A question somebody else raised
    /// stays open.
    fn answer_fork_hold(&mut self, key: &str) {
        if self.fork_hold_by.as_deref().is_none_or(|by| by == key) {
            self.clear_fork_hold();
        }
    }

    /// The question is answered, or our chain moved. A proven dead branch
    /// stays flagged for as long as we are on it.
    pub(super) fn clear_fork_hold(&mut self) {
        if let Some(dead) = &self.dead_branch {
            if self.chain.hash_at(dead.first) == Some(dead.hash) {
                let gap = (self.our_height() + 1).saturating_sub(dead.first);
                self.stalled_on_fork.store(true, Ordering::SeqCst);
                self.fork_rewind.store(gap, Ordering::SeqCst);
                self.fork_hold_by = None;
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
            || self.fork_question_open(now)
    }

    fn fork_question_open(&self, now: u64) -> bool {
        self.stalled_on_fork.load(Ordering::SeqCst)
            && now.saturating_sub(self.fork_hold_since) <= MAX_CATCHUP_WAIT_SECS
            && self
                .fork_hold_by
                .as_deref()
                .is_none_or(|by| self.forks.patience_left(by))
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
            ForkOutcome::Settled => {
                self.clear_fork_hold();
                self.credit_peer(key, now);
            }
            ForkOutcome::SameChain => self.answer_fork_hold(key),
            ForkOutcome::Lighter { .. } => {
                // Two nodes racing for the same height look like this for a
                // few seconds, many times a day. Worth a line once it lasts.
                if strikes == 2 {
                    tracing::info!(
                        "peer {label} stays on a branch with less work than ours (height {height})"
                    );
                }
                self.lift_dead_branch(key);
                self.answer_fork_hold(key);
            }
            ForkOutcome::Invalid => self.answer_fork_hold(key),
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
                self.lift_dead_branch(key);
                self.answer_fork_hold(key);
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
                    self.answer_fork_hold(key);
                } else if let Some(hash) = self.chain.hash_at(first) {
                    let before = self.dead_branch.as_ref();
                    let known = before.is_some_and(|d| d.first == first && d.hash == hash);
                    // The first peer to show it stays the one that can take it
                    // back, unless a seed says the same.
                    let keep = before.is_some_and(|d| {
                        if by_seed {
                            known && d.by_seed
                        } else {
                            known || d.by_seed
                        }
                    });
                    if !keep {
                        self.dead_branch = Some(DeadBranch {
                            first,
                            hash,
                            by: key.to_string(),
                            by_seed,
                        });
                    }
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

    /// Lowest block the peer still has when its tip is at `tip`. 0: all.
    fn first_kept(&self, _tip: u64) -> u64 {
        0
    }

    /// A stranger opened this connection.
    fn inbound(&self) -> bool {
        false
    }
}

/// The part of the chain a peer said in the handshake that it can serve.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct KeptBlocks {
    first: u64,
    /// Number of blocks kept. A pruned node drops one for every new one.
    count: u64,
}

impl KeptBlocks {
    pub(super) fn announced(first: u64, height: u64) -> Self {
        Self {
            first,
            count: height.saturating_add(1).saturating_sub(first),
        }
    }

    fn first_at(self, tip: u64) -> u64 {
        if self.first == 0 {
            return 0;
        }
        self.first
            .max(tip.saturating_add(1).saturating_sub(self.count))
    }
}

/// A connection opened only for this comparison.
struct StreamSource<'a> {
    stream: &'a mut TcpStream,
    kept: KeptBlocks,
    deadline: Instant,
}

impl BlockSource for StreamSource<'_> {
    fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>> {
        nightfall_p2p::request_blocks_by(self.stream, from, limit, self.deadline)
    }

    fn first_kept(&self, tip: u64) -> u64 {
        self.kept.first_at(tip)
    }
}

/// Messages and memory a comparison may put aside while it reads the session.
/// They are handled afterwards instead of being lost. A peer that sends more
/// than that meanwhile is not compared.
const MAX_PARKED: usize = 256;
const MAX_PARKED_BYTES: usize = 1 << 20;
/// Hashes are sent as 64 hex digits.
pub(super) const HASH_HEX_LEN: usize = 64;

/// Memory it takes to put `msg` aside, or `None` if nothing is lost without it.
///
/// Blocks are not kept: the `InvBlock` sent with each, or the next `Status`,
/// makes us ask for them again.
fn parking_cost(msg: &PeerMsg) -> Option<usize> {
    let extra = match msg {
        PeerMsg::GetBlocks { .. } | PeerMsg::GetStatus | PeerMsg::GetPeers => 0,
        PeerMsg::Status { tip: hash, .. } | PeerMsg::InvBlock { hash, .. }
            if hash.len() <= HASH_HEX_LEN =>
        {
            hash.capacity()
        }
        PeerMsg::Tx { tx } => body_memory(&tx.inputs, &tx.outputs, &tx.kernels),
        _ => return None,
    };
    Some(std::mem::size_of::<PeerMsg>() + extra)
}

/// Heap memory of a transaction's or a block's contents, spare room included.
/// Much less than their size on the wire for ordinary ones, but not for
/// whatever a peer may come up with.
fn body_memory(
    inputs: &Vec<nightfall_ledger::Input>,
    outputs: &Vec<nightfall_crypto::Output>,
    kernels: &Vec<nightfall_crypto::TxKernel>,
) -> usize {
    fn table<T>(items: &Vec<T>) -> usize {
        items.capacity() * std::mem::size_of::<T>()
    }
    let sealed: usize = outputs
        .iter()
        .map(|o| o.range_proof.0.capacity() + o.payload.capacity())
        .sum();
    table(inputs) + table(outputs) + table(kernels) + sealed
}

/// Give back the room that reading the block left unused, up to half of it.
fn trim(block: &mut Block) {
    let body = &mut block.body;
    for output in &mut body.outputs {
        output.range_proof.0.shrink_to_fit();
        output.payload.shrink_to_fit();
    }
    body.inputs.shrink_to_fit();
    body.outputs.shrink_to_fit();
    body.kernels.shrink_to_fit();
}

fn block_memory(block: &Block) -> usize {
    let body = &block.body;
    std::mem::size_of::<Block>() + body_memory(&body.inputs, &body.outputs, &body.kernels)
}

/// The live session itself. This is the only way to read the chain of a peer
/// that cannot be dialled.
struct SessionSource<'a> {
    reader: &'a mut BufReader<TcpStream>,
    sess: &'a SessionHandle,
    parked: &'a mut VecDeque<PeerMsg>,
    parked_bytes: usize,
    kept: KeptBlocks,
    deadline: Instant,
    /// Reading failed, perhaps in the middle of a message.
    broken: bool,
}

impl SessionSource<'_> {
    /// Waits out replies to requests already on their way, so that from here
    /// on every `Blocks` message answers the request just sent.
    fn settle(&mut self) -> std::io::Result<()> {
        // Some may still be waiting from the comparison before.
        self.parked_bytes = self.parked.iter().filter_map(parking_cost).sum();
        self.read_until_pong().map(drop)
    }

    /// Sends a ping and reads until its answer. Peers answer in order, so
    /// everything asked for before the ping has arrived by then.
    fn read_until_pong(&mut self) -> std::io::Result<Vec<Block>> {
        let mark: u64 = rand::random();
        self.sess.send(&PeerMsg::Ping { nonce: mark })?;
        let mut last = Vec::new();
        loop {
            let msg = nightfall_p2p::read_msg_by(self.reader, self.deadline)
                .inspect_err(|_| self.broken = true)?;
            match msg {
                PeerMsg::Pong { nonce } if nonce == mark => return Ok(last),
                PeerMsg::Ping { nonce } => self.sess.send(&PeerMsg::Pong { nonce })?,
                PeerMsg::Blocks { blocks } => last = blocks,
                other => self.park(other)?,
            }
        }
    }

    fn park(&mut self, msg: PeerMsg) -> std::io::Result<()> {
        let Some(cost) = parking_cost(&msg) else {
            return Ok(());
        };
        // Only the latest of these says anything.
        if matches!(msg, PeerMsg::Status { .. } | PeerMsg::InvBlock { .. }) {
            let kind = std::mem::discriminant(&msg);
            self.parked.retain(|m| std::mem::discriminant(m) != kind);
        }
        self.parked_bytes += cost;
        if self.parked_bytes > MAX_PARKED_BYTES || self.parked.len() >= MAX_PARKED {
            return Err(std::io::Error::other(
                "peer sends too much else while it is compared",
            ));
        }
        self.parked.push_back(msg);
        Ok(())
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

    fn first_kept(&self, tip: u64) -> u64 {
        self.kept.first_at(tip)
    }

    fn inbound(&self) -> bool {
        !self.sess.outbound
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

    // A pruned peer drops its oldest block with every new one, also while we
    // are asking. Then what we ask for is gone, and the search starts again a
    // block higher.
    let mut kept_from = source.first_kept(peer_h);
    for _ in 0..4 {
        match last_shared(state, source, our_h, peer_h, peer_tip, kept_from)? {
            Search::Shared(ancestor) => {
                return Ok(match shorter_peer_action(peer_h, ancestor) {
                    ShorterPeerAction::PushFrom(_) => None,
                    ShorterPeerAction::EvaluateFrom(first) => Some(first),
                })
            }
            Search::NothingShared => return Ok(Some(0)),
            Search::Dropped(height) => kept_from = height.saturating_add(1),
        }
    }
    anyhow::bail!("peer drops blocks faster than we can compare them")
}

enum Search {
    /// Highest block both chains have.
    Shared(u64),
    /// Not even the first one.
    NothingShared,
    /// A pruned peer no longer has the block at this height.
    Dropped(u64),
}

/// Find the last block both chains share, asking for no block below
/// `kept_from`.
fn last_shared(
    state: &SharedState,
    source: &mut dyn BlockSource,
    our_h: u64,
    peer_h: u64,
    peer_tip: &str,
    kept_from: u64,
) -> anyhow::Result<Search> {
    // The first block a pruned peer has still names the one before it. So a
    // split right below what it kept can be found, and from there on it has
    // everything we need.
    let lowest = kept_from.saturating_sub(1);
    let start = our_h.min(peer_h);
    if start < lowest || kept_from > peer_h {
        anyhow::bail!("peer only has blocks from {kept_from} on");
    }

    // A question the peer does not answer is not a mismatch. Keep it apart
    // from "no shared block", or a dropped connection reads as a dead branch.
    let failure: RefCell<Option<anyhow::Result<Search>>> = RefCell::new(None);
    let mut same_at = |height: u64| -> Option<bool> {
        if failure.borrow().is_some() {
            return None;
        }
        let fail = |why: anyhow::Result<Search>| {
            *failure.borrow_mut() = Some(why);
            None
        };
        let ours = state
            .lock()
            .ok()
            .and_then(|g| g.chain.hash_at(height))
            .map(|hash| hash.to_hex());
        let Some(ours) = ours else {
            return fail(Err(anyhow::anyhow!("our chain moved below {height}")));
        };
        if height == peer_h {
            return Some(ours == peer_tip);
        }
        let asked = height.max(kept_from);
        match source.blocks(asked, 1).map(|page| page.first().cloned()) {
            Ok(Some(b)) if b.header.height.0 == asked => {
                let theirs = if asked == height {
                    b.hash()
                } else {
                    b.header.prev_hash
                };
                Some(ours == theirs.to_hex())
            }
            Ok(None) if kept_from > 0 => fail(Ok(Search::Dropped(asked))),
            Ok(_) => fail(Err(anyhow::anyhow!("peer did not send block {asked}"))),
            Err(e) => fail(Err(e.into())),
        }
    };

    // Nearly every fork is inside the reorg window. Look there first; the
    // search over the whole chain costs about forty requests and only serves
    // to say how deep the split is.
    let mut found = ancestor_search_window(our_h, peer_h).and_then(|(start, back)| {
        highest_common_within(start, back.min(start - lowest), &mut same_at)
    });
    if found.is_none() {
        found = highest_common_within(start, start - lowest, &mut same_at);
    }
    if let Some(why) = failure.into_inner() {
        return why;
    }
    match found {
        Some(ancestor) => Ok(Search::Shared(ancestor)),
        None if lowest == 0 => Ok(Search::NothingShared),
        None => anyhow::bail!("the split is older than the blocks the peer kept"),
    }
}

/// Hash the proof of work of linked blocks on all cores, without the node
/// lock. One caller at a time: every worker takes 32 MiB.
pub(super) fn hash_in_turn(
    blocks: &[Block],
    params: nightfall_types::PowParams,
) -> Vec<Option<PowVerdict>> {
    let _turn = hashing_turn();
    precheck_pow(blocks, params, default_threads())
}

fn hashing_turn() -> std::sync::MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the rules demand of the headers of a branch, before any work is spent
/// on it. The same checks decide in the end; here they only come first.
struct HeaderRules {
    /// A chain that holds nothing but the headers the rules look back at.
    recent: Chain,
}

impl HeaderRules {
    fn new(network: NetworkId, before: &[CompactHeader]) -> anyhow::Result<Self> {
        let mut recent = Chain::new_fair(network)?;
        let from = before.len().saturating_sub(DIFFICULTY_WINDOW as usize + 1);
        recent.headers = before[from..].to_vec();
        Ok(Self { recent })
    }

    /// Whether `block` may follow. Shapes the block as the chain will store it.
    fn admit(&mut self, block: &mut Block) -> bool {
        let height = block.header.height;
        if !self.recent.binding_active_at(height) {
            block.body.strip_binding();
        }
        let hardened = self.recent.ledger.hardening_active(height);
        let ok = block.header.version == PROTOCOL_VERSION
            && !block.body.exceeds_size_limits_at(hardened)
            && block.header.difficulty == self.recent.next_difficulty()
            && (self.recent.headers.is_empty()
                || block.header.timestamp_unix > self.recent.median_time_past())
            && block.body.hash() == block.header.body_root;
        if ok {
            self.recent.headers.push(CompactHeader::from_block(block));
        }
        ok
    }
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
        return Ok(ForkOutcome::SameChain);
    };

    let (parent, our_work, our_len, can_rewind, params, min_difficulty, mut rules, memory) = {
        let g = lock(state)?;
        let parent = match first.checked_sub(1) {
            None => g.chain.genesis_hash,
            Some(ancestor) => match g.chain.hash_at(ancestor) {
                Some(hash) => hash,
                None => return Ok(ForkOutcome::Unresolved),
            },
        };
        let (before, ours) = g
            .chain
            .headers
            .split_at((first as usize).min(g.chain.headers.len()));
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
            HeaderRules::new(g.network, before)?,
            Arc::clone(&g.forks.memory),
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
    } else if our_len == 0 {
        // Nothing to give up: one page is as good as many, and the ordinary
        // catch-up fetches the rest.
        cap = cap.min(MAX_BLOCKS_PER_REQUEST);
    }

    let now = now_unix();
    let mut share = BranchShare {
        memory,
        inbound: source.inbound(),
        held: 0,
    };
    let mut suffix: Vec<Block> = Vec::new();
    let mut samples = WorkSamples::default();
    let mut read = 0usize;
    let mut work = 0u128;
    let mut last_difficulty = 1u64;
    // There is more of the branch than we looked at.
    let mut cut_short = false;
    let mut prev = parent;
    let mut next = first;
    'fetch: loop {
        if read >= cap {
            cut_short = next <= peer_h;
            break;
        }
        if shutdown.is_requested() || Instant::now() > deadline {
            return Ok(ForkOutcome::Unresolved);
        }
        let page = source.blocks(next, MAX_BLOCKS_PER_REQUEST)?;
        let received = page.len();
        for mut block in page {
            if block.header.height.0 != next || block.header.prev_hash != prev {
                // The peer changed chains between two pages.
                cut_short = true;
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
            if can_rewind {
                if !rules.admit(&mut block) {
                    return Ok(ForkOutcome::Invalid);
                }
                // Everything so far can be made up for free. The first block
                // has to have cost something before we hold on to more.
                if read == 0 && !all_valid(&hash_in_turn(std::slice::from_ref(&block), params), 1) {
                    return Ok(ForkOutcome::Invalid);
                }
                trim(&mut block);
                if !share.grow(block_memory(&block)) {
                    cut_short = true;
                    break 'fetch;
                }
            } else {
                samples.add(&block.header);
            }
            prev = block.hash();
            work = work.saturating_add(block.work());
            last_difficulty = block.header.difficulty;
            read += 1;
            if can_rewind {
                suffix.push(block);
            }
            let Some(after) = next_fetch_height(next) else {
                break 'fetch;
            };
            next = after;
        }
        if !continue_fetch_after_page(received, next, peer_h) {
            break;
        }
        if work > our_work && (!can_rewind || suffix.len() >= ENOUGH_SUFFIX) {
            break;
        }
    }

    if read == 0 {
        return Ok(ForkOutcome::Unresolved);
    }
    if work <= our_work {
        if cut_short {
            // What we have seen is lighter. The rest may not be.
            return Ok(ForkOutcome::Unresolved);
        }
        if !can_rewind {
            return Ok(ForkOutcome::TooDeep {
                first,
                heavier: false,
            });
        }
        // Difficulty can at most double against its average, so half the
        // missing work counted in blocks is a safe lower bound.
        let blocks = (our_work - work) / (u128::from(last_difficulty.max(1)) * 2);
        return Ok(ForkOutcome::Lighter {
            first,
            blocks_to_win: u64::try_from(blocks).unwrap_or(u64::MAX).max(1),
        });
    }
    if !can_rewind {
        return Ok(if samples.hold(params) {
            ForkOutcome::TooDeep {
                first,
                heavier: true,
            }
        } else {
            ForkOutcome::Invalid
        });
    }

    // All the work is checked before anything that others have to wait for:
    // copying the state under the node lock, freezing the tip.
    let verdicts = hash_in_turn(&suffix, params);
    if !all_valid(&verdicts, suffix.len()) {
        return Ok(ForkOutcome::Invalid);
    }
    if our_len == 0 {
        // Nothing to rewind: plain catch-up.
        let mut g = lock(state)?;
        if g.tip_frozen.load(Ordering::SeqCst) {
            return Ok(ForkOutcome::Unresolved);
        }
        let applied = g
            .chain
            .try_ingest_blocks_prechecked(suffix, &verdicts, now_unix())
            .unwrap_or(0);
        if applied == 0 {
            return Ok(ForkOutcome::Unresolved);
        }
        g.bump_tip();
        let _ = g.persist();
        tracing::info!("synced +{applied} blocks from {label}");
        return Ok(ForkOutcome::Settled);
    }
    let branch = Branch {
        blocks: suffix,
        verdicts,
        first,
        parent,
        _share: share,
    };
    switch_to(state, branch, label, deadline, shutdown)
}

fn all_valid(verdicts: &[Option<PowVerdict>], blocks: usize) -> bool {
    verdicts.len() == blocks && verdicts.iter().flatten().filter(|v| v.is_valid()).count() == blocks
}

/// A downloaded branch that is heavier than ours and has valid proof of work.
struct Branch {
    blocks: Vec<Block>,
    verdicts: Vec<Option<PowVerdict>>,
    first: u64,
    /// The block of ours it starts from.
    parent: Hash256,
    _share: BranchShare,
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
    branch: Branch,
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
    let first = branch.first;
    let ancestor = first.saturating_sub(1);
    for _ in 0..3 {
        let trial = {
            let g = lock(state)?;
            if g.chain.hash_at(ancestor) != Some(branch.parent) {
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
        match Chain::finish_suffix_prechecked(
            trial,
            branch.blocks.clone(),
            &branch.verdicts,
            now_unix(),
        ) {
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

/// A few blocks picked in proportion to the work they claim, to check their
/// proof of work. A branch with half its work made up passes once in 65,000
/// tries; one with a single huge claim fails at once.
///
/// Picked while reading, so that the rest does not have to be kept.
#[derive(Default)]
struct WorkSamples {
    total: u128,
    picks: Vec<BlockHeader>,
}

impl WorkSamples {
    fn add(&mut self, header: &BlockHeader) {
        let claimed = u128::from(header.difficulty);
        self.total = self.total.saturating_add(claimed);
        if self.picks.is_empty() {
            self.picks = vec![header.clone(); DEEP_POW_SAMPLES];
            return;
        }
        for pick in &mut self.picks {
            if rand::random::<u128>() % self.total < claimed {
                pick.clone_from(header);
            }
        }
    }

    fn hold(mut self, params: nightfall_types::PowParams) -> bool {
        self.picks.sort_unstable_by_key(|h| h.height.0);
        self.picks.dedup();
        let _turn = hashing_turn();
        !self.picks.is_empty()
            && self
                .picks
                .iter()
                .all(|h| nightfall_crypto::meets_difficulty(h.pow_hash(params), h.difficulty))
    }
}

// -------------------------------------------------------------- running ---

/// Compare chains with a live peer whose tip is not one of our blocks.
///
/// Returns at once when the peer was compared recently. A peer we dialled is
/// read over a second connection, on its own thread. Any other peer is read
/// over the session it opened; the caller's read loop waits meanwhile.
///
/// An error means that the session cannot be read any further.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_fork(
    state: &SharedState,
    sess: &SessionHandle,
    reader: &mut BufReader<TcpStream>,
    parked: &mut VecDeque<PeerMsg>,
    peer_h: u64,
    peer_tip: &str,
    shutdown: &Arc<Shutdown>,
    workers: &Arc<Workers>,
) -> anyhow::Result<()> {
    if shutdown.is_requested() {
        return Ok(());
    }
    let key = peer_key(&sess.key);
    let label = sess
        .key
        .split_once(':')
        .map(|(_, addr)| addr.to_string())
        .unwrap_or_else(|| sess.key.clone());
    let (in_session, kept) = {
        let mut g = lock(state)?;
        let g = &mut *g;
        let begun = g.forks.begin(
            &mut g.last_reorg_fetch,
            &key,
            sess.outbound,
            peer_h,
            now_unix(),
        );
        let Some(in_session) = begun else {
            return Ok(());
        };
        let kept = g.session_kept.get(&sess.key).copied().unwrap_or_default();
        (in_session, kept)
    };
    tracing::debug!("peer {label} is on another chain at height {peer_h} — comparing");

    if in_session {
        let mut source = SessionSource {
            reader,
            sess,
            parked,
            parked_bytes: 0,
            kept,
            deadline: Instant::now() + INBOUND_CHECK_LIMIT,
            broken: false,
        };
        let outcome = source.settle().map_err(anyhow::Error::from).and_then(|()| {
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
        let broken = source.broken;
        let ours_wins = match outcome {
            Ok(ForkOutcome::Lighter { first, .. }) if sess.outbound => Some(first),
            _ => None,
        };
        report(state, &key, &label, peer_h, outcome);
        if let Some(first) = ours_wins {
            // As after a comparison over a connection of its own, see below.
            push_blocks_via_session(state, sess, first, &label);
        }
        anyhow::ensure!(!broken, "session lost while comparing chains");
        return Ok(());
    }

    let st = Arc::clone(state);
    let stop = Arc::clone(shutdown);
    workers.spawn(move || {
        if let Err(e) = compare_over_new_connection(&st, &label, peer_h, &stop) {
            report(&st, &key, &label, peer_h, Err(e));
        }
    });
    Ok(())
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

/// Dial a peer, compare chains with it and report the answer.
fn compare_over_new_connection(
    state: &SharedState,
    addr: &str,
    claimed: u64,
    shutdown: &Arc<Shutdown>,
) -> anyhow::Result<()> {
    anyhow::ensure!(!shutdown.is_requested(), "shutting down");
    let deadline = Instant::now() + OUTBOUND_CHECK_LIMIT;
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

    let mut source = StreamSource {
        stream: &mut stream,
        kept: KeptBlocks::announced(intro.first_height, intro.height),
        deadline,
    };
    let outcome = judge_fork(
        state,
        &mut source,
        intro.height,
        &intro.tip,
        addr,
        OUTBOUND_CHECK_LIMIT,
        shutdown,
    )?;
    // Before the push below: what others wait for must not depend on how fast
    // the peer reads.
    report(state, addr, addr, claimed, Ok(outcome));

    // Ours is at least as heavy and the peer may not know: it may be unable
    // to dial us, and before 2.0.3 it never asks over a connection we opened.
    // Send our branch from where the two part; the peer judges it by the
    // usual rules.
    if let ForkOutcome::Lighter { first, .. } = outcome {
        push_blocks_to(state, &mut stream, first, addr);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
