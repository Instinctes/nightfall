//! The UTXO commitment set and the global supply invariant.
//!
//! # The invariant
//!
//! Summing the balance equation over every transaction that ever confirmed:
//!
//! ```text
//!   Σ UTXO − Σ kernel_excess  =  (total_minted − total_burned) · G
//! ```
//!
//! Anyone holding the UTXO set and the kernel set can evaluate this in one pass
//! and know, cryptographically, that not a single extra dark exists. If someone
//! ever found a way to inflate, this equation breaks and every node sees it.
//!
//! v4 had no such property. `total_minted_darks` was a plain counter that a
//! forged transaction never touched, and the 90 M cap was checked nowhere in
//! the ledger at all (audit findings C-01, S-01).

use curve25519_dalek::ristretto::RistrettoPoint;
use curve25519_dalek::traits::Identity;
use nightfall_crypto::{commit_public_value, domain, hash_multi, Commitment};
use nightfall_types::{Hash256, Height, NetworkId, MAX_SUPPLY_DARKS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// An unspent output as the chain remembers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UtxoEntry {
    /// One-time key that must sign to spend this output.
    pub output_pk: [u8; 32],
    /// Height at which it was created — drives coinbase maturity.
    pub height: u64,
    /// Coinbase outputs are subject to a maturity delay.
    pub is_coinbase: bool,
}

/// Coinbase outputs cannot be spent until this many blocks have passed.
///
/// Without maturity, a reorg that orphans a block also invalidates every
/// transaction that spent its subsidy, cascading arbitrarily far.
pub const COINBASE_MATURITY: u64 = 1_440; // ~6 h at 15 s blocks

/// Maturity per network. Mainnet gets the full delay; devnet gets a short one
/// so the spend path is actually testable without mining for six hours.
pub fn coinbase_maturity(network: NetworkId) -> u64 {
    match network {
        NetworkId::Mainnet => COINBASE_MATURITY,
        NetworkId::Testnet => 60,
        NetworkId::Devnet => 10,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UtxoSet {
    /// Sorted by commitment so the root is canonical.
    pub entries: BTreeMap<[u8; 32], UtxoEntry>,

    /// Running Σ of every entry's commitment point.
    ///
    /// `commitment_sum` used to walk the whole map and decompress every
    /// commitment, and `verify_supply_invariant` calls it once per block. That
    /// is O(n) point decompressions per block and O(n²) over a chain — with n
    /// growing, so it got worse every week. Measured on a running node: 1730
    /// of 2302 stack samples inside `verify_supply_invariant`, 1599 of those
    /// in `CompressedRistretto::decompress`. Proof of work, which the log line
    /// blamed, did not appear in the profile at all.
    ///
    /// Carried forward instead: add on insert, subtract on remove. Every
    /// mutation goes through those two methods — `entries` is only ever read
    /// from outside this file — so the running value cannot drift behind the
    /// map's back.
    ///
    /// Not serialised. A sum read from a file is a sum somebody else computed,
    /// and this one stands between the chain and coins minted out of nowhere.
    #[serde(skip)]
    sum: RistrettoPoint,

    /// Entries whose commitment does not decompress to a point.
    ///
    /// Such an entry has no contribution to add, so the running sum would
    /// silently be a sum over a *different* set than the one on disk. Counting
    /// them lets `commitment_sum` report None exactly as the walking version
    /// did, rather than returning a confident wrong answer.
    #[serde(skip)]
    malformed: usize,

    /// How many entries the running sum accounts for.
    ///
    /// This is what makes the optimisation safe to get wrong. The obvious
    /// design — rebuild the sum after loading — depends on every caller
    /// remembering to, and the one that forgets does not crash: it computes
    /// the supply invariant against a sum of zero entries, which is the exact
    /// check that stands between this chain and invented coins. A guard that
    /// fails silently in the direction of "no verification" is not a guard.
    ///
    /// So the count travels with the sum, and `commitment_sum` compares it to
    /// the map. Deserialisation leaves it at zero while `entries` is full, the
    /// two disagree, and the walking version runs. Being slow is recoverable;
    /// being confidently wrong here is not.
    #[serde(skip)]
    summed: usize,

    /// The Merkle leaf of every entry that went through [`Self::insert`],
    /// keyed like `entries`.
    ///
    /// The UTXO root is checked for every block, and recomputing all ~215,000
    /// leaf hashes for it was most of the cost of validating a block. A leaf
    /// depends only on its own entry, so it is computed once, on insert.
    ///
    /// Safe for the same reason `summed` is. `insert` and `remove` are the only
    /// paths that change `entries` and both keep this map in step, so its keys
    /// are always a subset of `entries` and each value is the leaf of the entry
    /// now stored under that key. A set built by deserialising has entries and
    /// no leaves; the counts then differ and [`Self::root`] hashes the leaves
    /// itself. Equal counts therefore mean an exact, complete cache.
    #[serde(skip)]
    leaves: BTreeMap<[u8; 32], Hash256>,

    /// Which leaf scheme `leaves` holds: the original, or the one from the
    /// hardening fork that also commits to the coinbase flag. The ledger
    /// keeps it in step with the height through [`Self::set_leaf_v2`].
    #[serde(skip)]
    leaf_v2: bool,
}

/// One Merkle leaf of the UTXO root. Consensus-critical: see [`UtxoSet::root`].
fn utxo_leaf(commit: &[u8; 32], e: &UtxoEntry) -> Hash256 {
    hash_multi(
        domain::MERKLE_LEAF,
        &[commit, &e.output_pk, &e.height.to_le_bytes()],
    )
}

/// Domain of the leaf from the hardening fork on.
const MERKLE_LEAF_V3: &[u8] = b"nightfall:merkle:leaf:v3";

/// The leaf from the hardening fork (2.0) on. Also commits to the coinbase
/// flag: the original leaf did not, so two UTXO sets that differ only in
/// which outputs are still maturing had the same root.
fn utxo_leaf_v3(commit: &[u8; 32], e: &UtxoEntry) -> Hash256 {
    hash_multi(
        MERKLE_LEAF_V3,
        &[
            commit,
            &e.output_pk,
            &e.height.to_le_bytes(),
            &[u8::from(e.is_coinbase)],
        ],
    )
}

fn leaf_in(v2: bool, commit: &[u8; 32], e: &UtxoEntry) -> Hash256 {
    if v2 {
        utxo_leaf_v3(commit, e)
    } else {
        utxo_leaf(commit, e)
    }
}

impl UtxoSet {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            sum: RistrettoPoint::identity(),
            malformed: 0,
            summed: 0,
            leaves: BTreeMap::new(),
            leaf_v2: false,
        }
    }

    /// Switch the cached leaves to the original (`false`) or the hardening
    /// (`true`) scheme. Recomputes every leaf when the scheme changes —
    /// once at the fork, and again only if a reorg crosses it.
    pub fn set_leaf_v2(&mut self, v2: bool) {
        if self.leaf_v2 == v2 && self.leaves.len() == self.entries.len() {
            return;
        }
        self.leaf_v2 = v2;
        self.leaves = self
            .entries
            .iter()
            .map(|(k, e)| (*k, leaf_in(v2, k, e)))
            .collect();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, commit: &Commitment) -> Option<&UtxoEntry> {
        self.entries.get(&commit.0)
    }

    pub fn contains(&self, commit: &Commitment) -> bool {
        self.entries.contains_key(&commit.0)
    }

    /// Add an unspent output. Returns `false`, and changes nothing, if the
    /// commitment is already in the set.
    ///
    /// Until 2.0 an existing entry was silently replaced — its key, height
    /// and coinbase flag rewritten while the commitment stayed. Validated
    /// blocks reject a duplicate commitment before they get here, but the
    /// replay paths that trust a file did not, and a replaced entry is not
    /// something anyone should be able to cause quietly.
    pub fn insert(&mut self, commit: Commitment, entry: UtxoEntry) -> bool {
        if self.entries.contains_key(&commit.0) {
            return false;
        }
        self.leaves
            .insert(commit.0, leaf_in(self.leaf_v2, &commit.0, &entry));
        self.entries.insert(commit.0, entry);
        self.summed += 1;
        match commit.point() {
            Some(p) => self.sum += p,
            None => self.malformed += 1,
        }
        true
    }

    pub fn remove(&mut self, commit: &Commitment) -> Option<UtxoEntry> {
        let gone = self.entries.remove(&commit.0);
        self.leaves.remove(&commit.0);
        if gone.is_some() {
            self.summed = self.summed.saturating_sub(1);
            match commit.point() {
                Some(p) => self.sum -= p,
                None => self.malformed = self.malformed.saturating_sub(1),
            }
        }
        gone
    }

    /// Running sum after removing `remove` and adding `add`, without mutating.
    ///
    /// `None` when the current sum cannot be stated or a commitment is not a
    /// point. Callers use it to reject a block before any entry changes.
    pub fn sum_after(
        &self,
        remove: impl IntoIterator<Item = Commitment>,
        add: impl IntoIterator<Item = Commitment>,
    ) -> Option<RistrettoPoint> {
        let mut sum = self.commitment_sum()?;
        for commit in remove {
            sum -= commit.point()?;
        }
        for commit in add {
            sum += commit.point()?;
        }
        Some(sum)
    }

    /// Σ of all unspent commitments.
    ///
    /// O(1) whenever the running sum covers the whole map, which is every
    /// path that built the set through `insert`/`remove` — that is, all of
    /// them today. Falls back to walking when the two disagree, which is what
    /// a deserialised set looks like.
    pub fn commitment_sum(&self) -> Option<RistrettoPoint> {
        if self.summed != self.entries.len() {
            return self.commitment_sum_by_walking();
        }
        if self.malformed > 0 {
            return None;
        }
        Some(self.sum)
    }

    /// The definition: Σ over the map, decompressing as it goes.
    ///
    /// Kept, not deleted. It is the fallback above, and it is what the tests
    /// pin the running sum against — an optimisation with no independent
    /// statement of what it should equal is an optimisation nobody can check.
    fn commitment_sum_by_walking(&self) -> Option<RistrettoPoint> {
        let mut acc = RistrettoPoint::identity();
        for k in self.entries.keys() {
            acc += Commitment(*k).point()?;
        }
        Some(acc)
    }

    /// Bring the running sum up to date with the entries.
    ///
    /// An optimisation, never a correctness requirement: `commitment_sum`
    /// already gives the right answer without it, just slowly. Call it after
    /// loading a set that did not come through `insert`.
    pub fn rebuild_sum(&mut self) {
        let mut acc = RistrettoPoint::identity();
        let mut bad = 0usize;
        for k in self.entries.keys() {
            match Commitment(*k).point() {
                Some(p) => acc += p,
                None => bad += 1,
            }
        }
        self.sum = acc;
        self.malformed = bad;
        self.summed = self.entries.len();
    }

    /// Merkle root over the sorted commitment set.
    ///
    /// O(n log n) per block. v4 recomputed an O(n) root after *every single
    /// transaction*, giving O(n²) per block — the chain would have ground to a
    /// halt within days (audit finding N-04). A Merkle Mountain Range would
    /// make this incremental; that is the next optimisation, not a correctness
    /// issue.
    pub fn root(&self) -> Hash256 {
        self.root_with(false)
    }

    /// The root in the original (`false`) or the hardening (`true`) leaf
    /// scheme. Uses the cache when it holds that scheme completely.
    pub fn root_with(&self, v2: bool) -> Hash256 {
        let threads = nightfall_crypto::default_threads();
        if self.leaf_v2 == v2 && self.leaves.len() == self.entries.len() {
            let cached: Vec<Hash256> = self.leaves.values().copied().collect();
            return merkle_root(&cached, |leaf| *leaf, SUBTREE_LEVELS, threads);
        }
        let entries: Vec<(&[u8; 32], &UtxoEntry)> = self.entries.iter().collect();
        merkle_root(
            &entries,
            |(commit, e)| leaf_in(v2, commit, e),
            SUBTREE_LEVELS,
            threads,
        )
    }
}

/// Leaves per independently hashed subtree: `2^SUBTREE_LEVELS`.
const SUBTREE_LEVELS: u32 = 12;

/// One level up: hash neighbours pairwise. A node without a neighbour is
/// paired with itself.
fn merkle_pair_up(level: &[Hash256]) -> Vec<Hash256> {
    level
        .chunks(2)
        .map(|pair| {
            let right = if pair.len() == 2 { pair[1] } else { pair[0] };
            hash_multi(domain::MERKLE, &[&pair[0].0, &right.0])
        })
        .collect()
}

/// Reduce a level to the single root above it.
fn merkle_fold(mut level: Vec<Hash256>) -> Hash256 {
    if level.is_empty() {
        return Hash256::ZERO;
    }
    while level.len() > 1 {
        level = merkle_pair_up(&level);
    }
    level[0]
}

/// The Merkle root over `items` in order, hashed on up to `threads` cores.
///
/// The root is a consensus value: every block header carries it and a node
/// that computes a different one rejects the block. This function changes how
/// long it takes to compute and must never change the result. The definition
/// is the plain one — hash each leaf, then pair neighbours level by level,
/// pairing a lone last node with itself, until one node is left
/// ([`merkle_fold`] over the leaf hashes).
///
/// Why it can be split: pairing is positional. With the leaves cut into runs
/// of `2^subtree_levels`, no pair below that level ever straddles two runs, so
/// each run can be reduced by exactly `subtree_levels` rounds on its own core
/// and the results are precisely the nodes the plain algorithm has at that
/// level. That holds for the short last run too: its lone nodes are paired
/// with themselves in the plain algorithm as well, because every run before
/// it contributes an even number of nodes at every level below the cut. The
/// rest of the tree is then folded as before.
///
/// It only holds when the tree is taller than the cut, so anything that fits
/// in one run — and anything too small to be worth starting threads for —
/// takes the plain path.
///
/// It was worth doing: at 215,000 unspent outputs the plain path costs about
/// 85 ms, it runs once per validated block, and a node catching up validates
/// tens of thousands of blocks.
fn merkle_root<T: Sync>(
    items: &[T],
    leaf: impl Fn(&T) -> Hash256 + Sync,
    subtree_levels: u32,
    threads: usize,
) -> Hash256 {
    let run = 1usize << subtree_levels;
    if threads <= 1 || items.len() < 4 * run {
        return merkle_fold(items.iter().map(&leaf).collect());
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    let runs: Vec<&[T]> = items.chunks(run).collect();
    let threads = threads.min(runs.len());
    // Runs are claimed one at a time rather than dealt out up front: cores
    // are not equally fast (efficiency cores, a busy machine), and a fixed
    // share makes the whole root wait for the slowest one.
    let next = AtomicUsize::new(0);
    let (leaf, runs, next) = (&leaf, &runs, &next);
    let done: Vec<Vec<(usize, Hash256)>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(move || {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(run) = runs.get(i) else {
                            break;
                        };
                        let mut level: Vec<Hash256> = run.iter().map(leaf).collect();
                        for _ in 0..subtree_levels {
                            level = merkle_pair_up(&level);
                        }
                        debug_assert_eq!(level.len(), 1);
                        mine.push((i, level[0]));
                    }
                    mine
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("merkle worker panicked"))
            .collect()
    });
    let mut tops = vec![Hash256::ZERO; runs.len()];
    for (i, top) in done.into_iter().flatten() {
        tops[i] = top;
    }
    merkle_fold(tops)
}

/// Running total of every kernel excess ever accepted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KernelAccumulator {
    /// Compressed running sum.
    pub sum: Commitment,
    pub count: u64,
}

impl Default for KernelAccumulator {
    fn default() -> Self {
        Self {
            sum: Commitment::identity(),
            count: 0,
        }
    }
}

impl KernelAccumulator {
    pub fn add(&mut self, excess: &Commitment) -> Option<()> {
        let acc = self.sum.point()?;
        let e = excess.point()?;
        self.sum = Commitment::from_point(acc + e);
        self.count += 1;
        Some(())
    }

    /// Fold a block's `k·H` kernel offset into the sum without counting it
    /// as a kernel. The identity (no offset) leaves the sum unchanged.
    pub fn add_offset(&mut self, offset: RistrettoPoint) -> Option<()> {
        if offset == RistrettoPoint::identity() {
            return Some(());
        }
        let acc = self.sum.point()?;
        self.sum = Commitment::from_point(acc + offset);
        Some(())
    }

    pub fn point(&self) -> Option<RistrettoPoint> {
        self.sum.point()
    }
}

/// Supply bookkeeping, cryptographically cross-checkable.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SupplyState {
    pub total_minted_darks: u64,
    pub total_burned_darks: u64,
}

impl SupplyState {
    /// Coins that actually exist: minted minus burned fees.
    pub fn circulating(&self) -> u64 {
        self.total_minted_darks
            .saturating_sub(self.total_burned_darks)
    }

    /// Hard cap check. This is the line that was entirely missing in v4.
    pub fn would_exceed_cap(&self, additional_mint: u64) -> bool {
        self.total_minted_darks
            .checked_add(additional_mint)
            .map(|t| t > MAX_SUPPLY_DARKS)
            .unwrap_or(true)
    }
}

/// Verify `Σ UTXO − Σ kernel_excess == circulating·G` for a sum that may not
/// be the set's current one. Applying a block projects the sum, checks this,
/// and only then mutates — so a rejected block never clones the UTXO map.
pub fn supply_equation_holds(
    utxo_sum: RistrettoPoint,
    kernels: &KernelAccumulator,
    supply: &SupplyState,
) -> Result<(), SupplyError> {
    let kernel_sum = kernels.point().ok_or(SupplyError::MalformedKernelSum)?;
    let expected = commit_public_value(supply.circulating());
    if utxo_sum - kernel_sum != expected {
        return Err(SupplyError::InvariantViolated);
    }
    if supply.total_minted_darks > MAX_SUPPLY_DARKS {
        return Err(SupplyError::CapExceeded);
    }
    Ok(())
}

/// Verify `Σ UTXO − Σ kernel_excess == circulating·G`.
pub fn verify_supply_invariant(
    utxos: &UtxoSet,
    kernels: &KernelAccumulator,
    supply: &SupplyState,
) -> Result<(), SupplyError> {
    let utxo_sum = utxos.commitment_sum().ok_or(SupplyError::MalformedUtxo)?;
    supply_equation_holds(utxo_sum, kernels, supply)
}

/// Is a coinbase output old enough to spend?
pub fn is_mature(entry: &UtxoEntry, spend_height: Height, maturity: u64) -> bool {
    if !entry.is_coinbase {
        return true;
    }
    spend_height.0 >= entry.height.saturating_add(maturity)
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SupplyError {
    #[error("malformed commitment in UTXO set")]
    MalformedUtxo,
    #[error("malformed kernel excess sum")]
    MalformedKernelSum,
    #[error("SUPPLY INVARIANT VIOLATED — coins exist that were never minted")]
    InvariantViolated,
    #[error("total minted exceeds the 90,000,000 NIGHT hard cap")]
    CapExceeded,
}

#[cfg(test)]
mod tests {
    use super::*;
    use curve25519_dalek::scalar::Scalar;
    use rand::rngs::OsRng;

    #[test]
    fn an_existing_entry_is_never_rewritten() {
        let mut set = UtxoSet::new();
        let c = Commitment::new(5, &Scalar::random(&mut OsRng));
        assert!(set.insert(c, entry()));
        let root = set.root_with(true);
        let other = UtxoEntry {
            output_pk: [9; 32],
            height: 999,
            is_coinbase: true,
        };
        assert!(
            !set.insert(c, other),
            "a second insert must report it changed nothing"
        );
        assert_eq!(set.get(&c), Some(&entry()));
        assert_eq!(set.root_with(true), root);
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn the_new_leaves_commit_to_the_coinbase_flag() {
        let c = Commitment::new(5, &Scalar::random(&mut OsRng));
        let (mut a, mut b) = (UtxoSet::new(), UtxoSet::new());
        let mut coinbase = entry();
        coinbase.is_coinbase = !coinbase.is_coinbase;
        a.insert(c, entry());
        b.insert(c, coinbase);
        assert_eq!(
            a.root_with(false),
            b.root_with(false),
            "the old scheme could not tell them apart"
        );
        assert_ne!(a.root_with(true), b.root_with(true));
        // Switching the cache back and forth gives the same answers as
        // computing without it.
        let (v1, v2) = (a.root_with(false), a.root_with(true));
        a.set_leaf_v2(true);
        assert_eq!((a.root_with(false), a.root_with(true)), (v1, v2));
        a.set_leaf_v2(false);
        assert_eq!((a.root_with(false), a.root_with(true)), (v1, v2));
    }

    fn entry() -> UtxoEntry {
        UtxoEntry {
            output_pk: [0u8; 32],
            height: 0,
            is_coinbase: false,
        }
    }

    /// The running sum must equal the definition after any mix of operations.
    ///
    /// Not a smoke test. `commitment_sum` is one side of the equation that
    /// decides whether coins were minted from nothing, and it was just
    /// replaced by a value carried forward across thousands of mutations. If
    /// it drifts, the invariant still "passes" — against the wrong number.
    #[test]
    fn the_running_sum_equals_walking_the_set_after_any_sequence() {
        use rand::Rng;
        let mut rng = OsRng;
        let mut utxos = UtxoSet::new();
        let mut live: Vec<Commitment> = Vec::new();

        for step in 0..400 {
            // Insert, remove, re-insert, and remove things that were never
            // there — every path that touches the counters.
            let roll: u8 = rng.gen_range(0..100);
            if roll < 55 || live.is_empty() {
                let c = Commitment::new(rng.gen_range(0..1_000u64), &Scalar::random(&mut rng));
                utxos.insert(c, entry());
                live.push(c);
            } else if roll < 75 {
                let i = rng.gen_range(0..live.len());
                let c = live.swap_remove(i);
                utxos.remove(&c);
            } else if roll < 90 {
                // Re-insert something already present: must not double-count.
                let c = live[rng.gen_range(0..live.len())];
                utxos.insert(c, entry());
            } else {
                // Remove something absent: must not touch the sum.
                let c = Commitment::new(7, &Scalar::random(&mut rng));
                utxos.remove(&c);
            }

            assert_eq!(
                utxos.commitment_sum().map(|p| p.compress()),
                utxos.commitment_sum_by_walking().map(|p| p.compress()),
                "running sum drifted from the definition at step {step}",
            );
            assert_eq!(utxos.summed, utxos.entries.len(), "counter drifted");
        }
    }

    /// A deserialised set has no running sum, and must still answer correctly.
    ///
    /// This is the trap the counter exists for. Without it the sum would come
    /// back as the identity — a supply invariant computed over zero entries,
    /// which is the check silently switching itself off.
    #[test]
    fn a_deserialised_set_still_reports_the_real_sum() {
        let mut utxos = UtxoSet::new();
        for v in 1..25u64 {
            utxos.insert(Commitment::new(v, &Scalar::random(&mut OsRng)), entry());
        }
        let want = utxos.commitment_sum().expect("well-formed").compress();

        // Exactly what serde leaves behind: the map is restored, the three
        // #[serde(skip)] fields are at their defaults. Built by hand rather
        // than through a serialiser because the map is keyed by [u8; 32] —
        // JSON refuses it outright — and the point of the test is the state,
        // not the format that produces it.
        let round = UtxoSet {
            entries: utxos.entries.clone(),
            sum: RistrettoPoint::identity(),
            malformed: 0,
            summed: 0,
            leaves: BTreeMap::new(),
            leaf_v2: false,
        };
        assert_eq!(round.entries.len(), utxos.entries.len());
        assert_eq!(
            round.commitment_sum().expect("still computable").compress(),
            want,
            "a set that came back from a file reported a different supply",
        );

        // And after rebuilding it takes the fast path with the same answer.
        let mut rebuilt = round;
        rebuilt.rebuild_sum();
        assert_eq!(rebuilt.summed, rebuilt.entries.len());
        assert_eq!(rebuilt.commitment_sum().unwrap().compress(), want);
    }

    #[test]
    fn invariant_holds_for_a_clean_mint() {
        // Mint 100: one output of 100 with blind b, kernel excess b·H.
        let b = Scalar::random(&mut OsRng);
        let mut utxos = UtxoSet::new();
        utxos.insert(Commitment::new(100, &b), entry());

        let mut kernels = KernelAccumulator::default();
        let excess = Commitment::from_point(nightfall_crypto::generator_h() * b);
        kernels.add(&excess).unwrap();

        let supply = SupplyState {
            total_minted_darks: 100,
            total_burned_darks: 0,
        };
        assert!(verify_supply_invariant(&utxos, &kernels, &supply).is_ok());
    }

    #[test]
    fn invariant_catches_phantom_coins() {
        // Same as above but the UTXO secretly holds 1_000_000 instead of 100.
        let b = Scalar::random(&mut OsRng);
        let mut utxos = UtxoSet::new();
        utxos.insert(Commitment::new(1_000_000, &b), entry());

        let mut kernels = KernelAccumulator::default();
        kernels
            .add(&Commitment::from_point(nightfall_crypto::generator_h() * b))
            .unwrap();

        let supply = SupplyState {
            total_minted_darks: 100,
            total_burned_darks: 0,
        };
        assert_eq!(
            verify_supply_invariant(&utxos, &kernels, &supply),
            Err(SupplyError::InvariantViolated),
            "the whole point of the invariant"
        );
    }

    #[test]
    fn fee_burn_is_reflected() {
        // Mint 100, burn 10 as fee: circulating is 90.
        let b1 = Scalar::random(&mut OsRng);
        let b2 = Scalar::random(&mut OsRng);
        let mut utxos = UtxoSet::new();
        utxos.insert(Commitment::new(90, &b2), entry());

        let mut kernels = KernelAccumulator::default();
        // coinbase kernel: excess = b1
        kernels
            .add(&Commitment::from_point(
                nightfall_crypto::generator_h() * b1,
            ))
            .unwrap();
        // spend kernel: excess = b2 − b1
        kernels
            .add(&Commitment::from_point(
                nightfall_crypto::generator_h() * (b2 - b1),
            ))
            .unwrap();

        let supply = SupplyState {
            total_minted_darks: 100,
            total_burned_darks: 10,
        };
        assert!(verify_supply_invariant(&utxos, &kernels, &supply).is_ok());
    }

    #[test]
    fn cap_is_enforced() {
        let s = SupplyState {
            total_minted_darks: MAX_SUPPLY_DARKS,
            total_burned_darks: 0,
        };
        assert!(s.would_exceed_cap(1));
        assert!(!s.would_exceed_cap(0));
    }

    #[test]
    fn root_is_order_independent_and_changes_with_content() {
        let b = Scalar::random(&mut OsRng);
        let c1 = Commitment::new(1, &b);
        let c2 = Commitment::new(2, &b);

        let mut a = UtxoSet::new();
        a.insert(c1, entry());
        a.insert(c2, entry());

        let mut b2 = UtxoSet::new();
        b2.insert(c2, entry());
        b2.insert(c1, entry());

        assert_eq!(
            a.root(),
            b2.root(),
            "root must not depend on insertion order"
        );

        b2.remove(&c1);
        assert_ne!(a.root(), b2.root());
    }

    #[test]
    fn coinbase_maturity_is_enforced() {
        let m = COINBASE_MATURITY;
        let cb = UtxoEntry {
            output_pk: [0u8; 32],
            height: 10,
            is_coinbase: true,
        };
        assert!(!is_mature(&cb, Height(10), m));
        assert!(!is_mature(&cb, Height(10 + m - 1), m));
        assert!(is_mature(&cb, Height(10 + m), m));
        // Regular outputs are always spendable.
        assert!(is_mature(&entry(), Height(0), m));
    }

    #[test]
    fn maturity_differs_per_network() {
        assert_eq!(coinbase_maturity(NetworkId::Mainnet), COINBASE_MATURITY);
        assert!(coinbase_maturity(NetworkId::Devnet) < COINBASE_MATURITY);
        assert!(coinbase_maturity(NetworkId::Testnet) < COINBASE_MATURITY);
    }

    /// The root as it was defined before it was split across cores, written
    /// out again here on purpose: the test must not share code with what it
    /// tests.
    fn plain_root(items: &[u64]) -> Hash256 {
        if items.is_empty() {
            return Hash256::ZERO;
        }
        let mut level: Vec<Hash256> = items.iter().map(test_leaf).collect();
        while level.len() > 1 {
            let mut next = Vec::with_capacity(level.len().div_ceil(2));
            for chunk in level.chunks(2) {
                let right = if chunk.len() == 2 { chunk[1] } else { chunk[0] };
                next.push(hash_multi(domain::MERKLE, &[&chunk[0].0, &right.0]));
            }
            level = next;
        }
        level[0]
    }

    fn test_leaf(n: &u64) -> Hash256 {
        hash_multi(domain::MERKLE_LEAF, &[&n.to_le_bytes()])
    }

    #[test]
    fn the_split_root_is_the_plain_root_for_every_size_and_cut() {
        // Small cuts make every boundary case cheap to reach: a last run of
        // one leaf, of exactly a full run, one short of it, and trees just
        // over and just under the point where the split path starts.
        let items: Vec<u64> = (0..300).collect();
        for subtree_levels in 0..=5u32 {
            for threads in [1usize, 2, 5] {
                for n in 0..=items.len() {
                    assert_eq!(
                        merkle_root(&items[..n], test_leaf, subtree_levels, threads),
                        plain_root(&items[..n]),
                        "n={n} subtree_levels={subtree_levels} threads={threads}"
                    );
                }
            }
        }
    }

    /// The root without any cache, straight from the definition.
    fn uncached_root(set: &UtxoSet) -> Hash256 {
        let leaves: Vec<Hash256> = set.entries.iter().map(|(c, e)| utxo_leaf(c, e)).collect();
        if leaves.is_empty() {
            return Hash256::ZERO;
        }
        let mut level = leaves;
        while level.len() > 1 {
            let mut next = Vec::with_capacity(level.len().div_ceil(2));
            for chunk in level.chunks(2) {
                let right = if chunk.len() == 2 { chunk[1] } else { chunk[0] };
                next.push(hash_multi(domain::MERKLE, &[&chunk[0].0, &right.0]));
            }
            level = next;
        }
        level[0]
    }

    fn key(i: u64) -> Commitment {
        let mut c = [0u8; 32];
        c[..8].copy_from_slice(&i.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes());
        c[31] = (i % 7) as u8;
        Commitment(c)
    }

    #[test]
    fn the_leaf_cache_never_changes_the_root() {
        // Insert, replace (same key, new height and key), remove, re-insert:
        // after every step the cached root must equal the definition.
        let mut set = UtxoSet::new();
        let mut x = 1u64;
        for step in 0..3_000u64 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let k = key(x % 900);
            match x >> 62 {
                0 | 1 => {
                    set.insert(
                        k,
                        UtxoEntry {
                            output_pk: [(step % 251) as u8; 32],
                            height: step,
                            is_coinbase: step % 3 == 0,
                        },
                    );
                }
                _ => {
                    set.remove(&k);
                }
            }
            if step % 97 == 0 || step < 20 {
                assert_eq!(set.root(), uncached_root(&set), "step {step}");
            }
        }
        assert_eq!(set.root(), uncached_root(&set));
    }

    #[test]
    fn a_deserialised_set_falls_back_and_stays_correct_after_edits() {
        let mut set = UtxoSet::new();
        for i in 0..500 {
            set.insert(
                key(i),
                UtxoEntry {
                    output_pk: [1; 32],
                    height: i,
                    is_coinbase: false,
                },
            );
        }
        // What deserialising produces: the entries, and none of the skipped
        // running state. (JSON cannot carry these byte-array keys, so build it
        // directly, as the running-sum test above does.)
        let mut loaded = UtxoSet {
            entries: set.entries.clone(),
            sum: RistrettoPoint::identity(),
            malformed: 0,
            summed: 0,
            leaves: BTreeMap::new(),
            leaf_v2: false,
        };
        // No cached leaves after loading: the root is computed from entries.
        assert_eq!(loaded.root(), set.root());
        // Mixed edits: some entries cached, some not. Still the definition.
        for i in 0..200 {
            loaded.remove(&key(i * 2));
        }
        for i in 500..700 {
            loaded.insert(
                key(i),
                UtxoEntry {
                    output_pk: [2; 32],
                    height: i,
                    is_coinbase: true,
                },
            );
        }
        assert_eq!(loaded.root(), uncached_root(&loaded));
        // Removing every loaded entry leaves only cached ones; still exact.
        for i in 0..500 {
            loaded.remove(&key(i));
        }
        assert_eq!(loaded.root(), uncached_root(&loaded));
        assert_eq!(loaded.leaves.len(), loaded.entries.len());
    }

    #[test]
    fn the_split_root_is_the_plain_root_at_the_real_cut() {
        let run = 1usize << SUBTREE_LEVELS;
        let items: Vec<u64> = (0..(run * 9 + 5) as u64).collect();
        for n in [
            run * 4 - 1,
            run * 4,
            run * 4 + 1,
            run * 5,
            run * 8 - 1,
            run * 8,
            run * 8 + 1,
            run * 9 + 5,
        ] {
            for threads in [2usize, 7, 64] {
                assert_eq!(
                    merkle_root(&items[..n], test_leaf, SUBTREE_LEVELS, threads),
                    plain_root(&items[..n]),
                    "n={n} threads={threads}"
                );
            }
        }
    }

    #[test]
    fn a_large_set_root_matches_the_plain_definition() {
        // Through the real entry point, with real entries and enough of them
        // to take the split path whatever this machine's core count.
        let mut set = UtxoSet::default();
        for i in 0..((4usize << SUBTREE_LEVELS) + 37) {
            let mut commit = [0u8; 32];
            commit[..8].copy_from_slice(&(i as u64).to_be_bytes());
            commit[8] = (i % 251) as u8;
            set.insert(
                Commitment(commit),
                UtxoEntry {
                    output_pk: [(i % 256) as u8; 32],
                    height: i as u64,
                    is_coinbase: i % 3 == 0,
                },
            );
        }
        let mut level: Vec<Hash256> = set
            .entries
            .iter()
            .map(|(commit, e)| {
                hash_multi(
                    domain::MERKLE_LEAF,
                    &[commit, &e.output_pk, &e.height.to_le_bytes()],
                )
            })
            .collect();
        while level.len() > 1 {
            let mut next = Vec::with_capacity(level.len().div_ceil(2));
            for chunk in level.chunks(2) {
                let right = if chunk.len() == 2 { chunk[1] } else { chunk[0] };
                next.push(hash_multi(domain::MERKLE, &[&chunk[0].0, &right.0]));
            }
            level = next;
        }
        assert_eq!(set.root(), level[0]);
    }
}
