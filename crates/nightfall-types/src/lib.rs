//! Core types for **NIGHTFALLCOIN** (`NIGHT`).

use serde::{Deserialize, Serialize};
use std::fmt;

pub const COIN_NAME: &str = "NIGHTFALLCOIN";
pub const TICKER: &str = "NIGHT";
pub const PROTOCOL_NAME: &str = "nightfall";

/// Protocol v8 — Nightproof on a new genesis.
///
/// Folded into `GenesisConfig`. Bumping it produces a different genesis hash,
/// so every earlier chain (v4 unsound, v5–v7 abandoned) cannot mix with this
/// one. See `docs/HISTORY.md` and `docs/RESET.md`.
pub const PROTOCOL_VERSION: u32 = 8;

/// P2P handshake version. Raised so 0.6.x nodes cannot complete a handshake
/// with this genesis. Not a wire-format change — the messages are the same.
pub const WIRE_VERSION: u32 = 6;

/// 1 NIGHT = 10^8 darks.
pub const DARKS_PER_NIGHT: u64 = 100_000_000;
pub const MAX_SUPPLY_NIGHT: u64 = 90_000_000;
pub const MAX_SUPPLY_DARKS: u64 = MAX_SUPPLY_NIGHT * DARKS_PER_NIGHT;
pub const INITIAL_BLOCK_REWARD_NIGHT: u64 = 6;
pub const HALVING_INTERVAL_BLOCKS: u64 = 7_500_000;
pub const TARGET_BLOCK_TIME_SECS: u64 = 15;
pub const NIGHT_ASSET_ID: u32 = 0;

/// Difficulty is retargeted on **every** block using a linearly-weighted moving
/// average over this window (Zawy LWMA-1).
///
/// v4 retargeted once every 240 blocks by ±1 "leading zero bit", i.e. the
/// difficulty could only double or halve per hour and was hard-capped at 28
/// bits ≈ 2.7·10⁸ hashes. A laptop could out-mine the entire network and
/// rewrite history. See audit finding N-02.
pub const DIFFICULTY_WINDOW: u64 = 90;

/// Difficulty may never drop below this, so a chain can never be rewritten for
/// free after a hashrate collapse.
///
/// Calibrated for Nighthash-v2: one CPU core produces roughly 90 hashes per
/// second at mainnet parameters, so this floor still costs ~20 seconds of
/// single-core work per block even if all other miners vanish.
pub const MIN_DIFFICULTY: u64 = 2_000;

/// Block hashes this build refuses to disagree with, newest last.
///
/// Two jobs, and the first is the one that matters.
///
/// **Safety.** A checkpoint makes a deep rewrite impossible rather than merely
/// expensive. `MAX_REORG_DEPTH` already bounds how far back a peer may drag us,
/// but the bound is relative — a node that was offline for a month has no
/// opinion about which month it missed. A pinned hash gives it one, and it
/// costs a comparison.
///
/// **Speed.** Nighthash-v2 verification is symmetric with mining: ~11 ms per
/// block. At 2.1 million blocks a year that is six hours of pure CPU to sync a
/// one-year-old chain and a week once blocks carry real transactions. Below a
/// pinned height the proof of work is not re-hashed, because a chain that
/// links correctly *and* arrives at the pinned hash cannot be a different
/// chain — only the same one, replayed.
///
/// Honest about what it is: a trust assumption. You are trusting whoever built
/// the binary not to have pinned a hash from a chain of their own. That is
/// weaker than verifying every hash yourself, which is why
/// `--no-assume-valid` exists and why every entry here must be reproducible:
///
/// ```text
/// cargo run --release -p nightfall-node --example checkpoint -- <height>
/// ```
///
/// Each entry below was computed on two independent machines — an operator
/// laptop and the Frankfurt seed — and the block compared byte for byte before
/// it was written down. Never add one from a single source.
pub const CHECKPOINTS: &[(u64, &str)] = &[
    // Cross-checked 21 Aug 2026 against seed2.nightfallcoin.org.
    (
        25_000,
        "71c8b97b1e8a20f9f29d9e873110e41223b0c96aa9ce773feaee78c97bdd247e",
    ),
    // 5,000 blocks after the binding rules activated at 500,000, and more
    // than `MAX_REORG_DEPTH` below the tip when it was taken. Computed
    // 12 Nov 2026 from an operator laptop's chain file and cross-checked
    // against the seed node that serves nightfallcoin.org/chain.json: hash,
    // parent and UTXO root all agree.
    (
        505_000,
        "3040e4304bec02a902124976d7ba76de0209a020086d7b9a896e2d00b2f9564f",
    ),
    // Computed 18 Nov 2026 from an operator's chain file and cross-checked
    // against the seed node that serves nightfallcoin.org/chain.json: hash,
    // parent and UTXO root all agree. Taken ~9,000 blocks below the tip at the
    // time, far beyond `MAX_REORG_DEPTH`.
    (
        530_000,
        "f885562490653963b509c0914fb6a49cef6cb96a20b729e953d5a33c96d453a9",
    ),
    // Computed 19 Nov 2026 by a separate node that validated every block from
    // 533,143 itself, and cross-checked against the seed that serves
    // nightfallcoin.org/chain.json: hash, parent and UTXO root agree. ~5,000
    // blocks below the tip at the time, far beyond `MAX_REORG_DEPTH`.
    (
        540_000,
        "a877ec3af6f7c800ac8197e805fd7e67c196ffc5f922c8ac9478d72a114644ef",
    ),
];

/// The pinned hash for `height`, if this build has an opinion about it.
pub fn checkpoint_at(height: u64) -> Option<&'static str> {
    CHECKPOINTS
        .iter()
        .find(|(h, _)| *h == height)
        .map(|(_, hash)| *hash)
}

/// Highest pinned height, or 0 when a build carries no checkpoints.
pub fn highest_checkpoint_height() -> u64 {
    CHECKPOINTS.iter().map(|(h, _)| *h).max().unwrap_or(0)
}

/// Proof-of-work parameters for Nighthash-v2 (Argon2id).
///
/// Memory-hardness is the point: an attacker must supply `memory_kib` of fast
/// RAM per parallel hashing unit, which is what makes purpose-built hardware
/// uneconomical relative to ordinary CPUs. Blake3 — used by v4 — offered no
/// such barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowParams {
    /// Memory per hash, in KiB.
    pub memory_kib: u32,
    /// Passes over memory.
    pub iterations: u32,
    /// Parallel lanes.
    pub lanes: u32,
}

impl PowParams {
    pub fn memory_bytes(&self) -> u64 {
        self.memory_kib as u64 * 1024
    }
}

/// Mainnet activation height of the binding rules. See
/// [`NetworkId::binding_fork_height`].
pub const BINDING_FORK_HEIGHT_MAINNET: u64 = 500_000;

/// Mainnet activation height of the 2.0 hardening rules. See
/// [`NetworkId::hardening_fork_height`].
pub const HARDENING_FORK_HEIGHT_MAINNET: u64 = 720_000;

/// Max timestamp drift into the future (seconds).
///
/// v4 allowed ±2 h on a 15-second chain, which is 480 block intervals of
/// slack — ample room to manipulate the retarget (time-warp).
pub const MAX_FUTURE_DRIFT_SECS: u64 = 120;

/// Number of blocks used for the median-time-past rule. A block's timestamp
/// must be strictly greater than the median of the previous `MTP_WINDOW`.
pub const MTP_WINDOW: usize = 11;

/// Solve-time clamps for LWMA, expressed in multiples of the target.
pub const LWMA_MIN_SOLVETIME_FACTOR: i64 = -5;
pub const LWMA_MAX_SOLVETIME_FACTOR: i64 = 6;

/// Hard ceiling on serialized block size, enforced before deserialization.
pub const MAX_BLOCK_BYTES: usize = 2 * 1024 * 1024;
/// Hard ceiling on any single P2P message.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkId {
    Mainnet,
    Testnet,
    Devnet,
}

impl NetworkId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
            Self::Devnet => "devnet",
        }
    }

    /// Starting difficulty. Work per block equals the difficulty value, and a
    /// hash is valid when `hash · difficulty < 2^256`.
    pub fn initial_difficulty(self) -> u64 {
        match self {
            // Measured with `cargo run -p nightfall-crypto --example powbench`
            // on an Apple M3 Pro (10 mining threads):
            //   devnet  22,268 H/s · testnet 2,351 H/s · mainnet 489 H/s
            // Difficulty ≈ hashrate × 15 s target.
            Self::Devnet => 60, // deliberately trivial; tests must be fast
            Self::Testnet => 30_000,
            Self::Mainnet => 5_000, // ≈ 10 s here, ≈ 25 s on a modest laptop
        }
    }

    /// Floor below which difficulty is never allowed to fall.
    pub fn min_difficulty(self) -> u64 {
        match self {
            Self::Devnet => 1,
            Self::Testnet => 1_000,
            Self::Mainnet => MIN_DIFFICULTY,
        }
    }

    /// Domain separation context bound into range proofs, so a proof made for
    /// one network can never be replayed on another.
    pub fn proof_context(self) -> &'static [u8] {
        match self {
            Self::Mainnet => b"nightfall:mainnet:v8",
            Self::Testnet => b"nightfall:testnet:v8",
            Self::Devnet => b"nightfall:devnet:v8",
        }
    }

    /// Addresses every node dials on startup, in addition to any peer the user
    /// adds by hand or via `SEED_NODE`.
    ///
    /// Seed nodes exist to solve exactly one problem: a fresh install has no
    /// way to find the network, and a miner with no peers silently builds a
    /// private fork that gets discarded the moment it connects to anyone.
    ///
    /// **To publish a seed node**, put its `host:port` here and ship a new
    /// build. A DNS name is preferable to a bare IP — it survives the address
    /// changing, which a home connection eventually will. Hostnames are
    /// resolved at dial time, so dynamic DNS works.
    ///
    /// A name that does not resolve is harmless: the dial fails, it is logged,
    /// and the node carries on with manually added peers. That is why the entry
    /// below can ship before the machine behind it is reachable.
    ///
    /// One seed is a single point of failure for *discovery only* — no seed can
    /// forge a block, hide one, or change the rules, because every node
    /// validates independently. But if it is down, a fresh install finds
    /// nobody. A second operator on unrelated hardware is worth more here than
    /// any amount of hardening on the first.
    pub fn seed_nodes(self) -> &'static [&'static str] {
        match self {
            // Three entries, deliberately. A name that does not resolve costs a
            // failed dial and a log line, so listing a seed before it is
            // reachable is harmless — while listing only one means every new
            // install depends on a single machine staying up.
            //
            // All three currently belong to the same operator, which halves the
            // benefit: they share an owner. They do not share a provider:
            // seed is Contabo, seed3 is OVH. A seed run by somebody else
            // would still be worth more than a fourth run by us.
            Self::Mainnet => &[
                "seed.nightfallcoin.org:17891",
                "seed2.nightfallcoin.org:17891",
                "seed3.nightfallcoin.org:17891",
            ],
            // No public testnet seed yet — pass --connect by hand.
            Self::Testnet => &[],
            // Devnet is local by definition.
            Self::Devnet => &[],
        }
    }

    /// Proof-of-work parameters. Consensus-critical: a node using different
    /// values computes different hashes and forks itself off the network.
    pub fn pow_params(self) -> PowParams {
        match self {
            // 32 MiB per hash. A dedicated ASIC would need that much fast RAM
            // per parallel core, which is where the economics stop working.
            Self::Mainnet => PowParams {
                memory_kib: 32 * 1024,
                iterations: 1,
                lanes: 1,
            },
            Self::Testnet => PowParams {
                memory_kib: 8 * 1024,
                iterations: 1,
                lanes: 1,
            },
            // Deliberately cheap so the test suite and local development do not
            // spend their lives hashing. Devnet has no economic security.
            Self::Devnet => PowParams {
                memory_kib: 1024,
                iterations: 1,
                lanes: 1,
            },
        }
    }

    /// First height at which the binding rules apply: fresh input keys, the
    /// block-wide key balance, kernel offsets, the coinbase opening rule and
    /// bounded fees. Below it a block is validated exactly as 1.0.x did.
    ///
    /// Consensus-critical. Moving it is a new release, and only before the
    /// old height has been reached.
    pub fn binding_fork_height(self) -> u64 {
        match self {
            Self::Mainnet => BINDING_FORK_HEIGHT_MAINNET,
            Self::Testnet => 0,
            // Low but not zero, so the test suite can mine across the fork
            // and check both rule sets on one chain.
            Self::Devnet => 20,
        }
    }

    /// First block validated under the 2.0 hardening rules: smaller block
    /// limits that always fit one network message, a bounded output payload,
    /// and a UTXO root that also commits to the coinbase flag.
    ///
    /// Consensus-critical, like [`Self::binding_fork_height`].
    pub fn hardening_fork_height(self) -> u64 {
        match self {
            Self::Mainnet => HARDENING_FORK_HEIGHT_MAINNET,
            Self::Testnet => 0,
            // After the binding fork, so devnet tests cross both.
            Self::Devnet => 40,
        }
    }

    pub fn default_p2p_port(self) -> u16 {
        match self {
            Self::Mainnet => 17891,
            Self::Testnet => 17892,
            Self::Devnet => 17893,
        }
    }

    pub fn default_rpc_port(self) -> u16 {
        match self {
            Self::Mainnet => 17881,
            Self::Testnet => 17882,
            Self::Devnet => 17883,
        }
    }
}

impl fmt::Display for NetworkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Amount(pub u64);

impl Amount {
    pub const ZERO: Self = Self(0);

    pub fn from_night(whole: u64) -> Option<Self> {
        whole.checked_mul(DARKS_PER_NIGHT).map(Self)
    }

    pub fn from_darks(darks: u64) -> Self {
        Self(darks)
    }

    pub fn darks(self) -> u64 {
        self.0
    }

    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    pub fn checked_sub(self, other: Self) -> Option<Self> {
        self.0.checked_sub(other.0).map(Self)
    }

    /// `whole.frac` with 8 decimals, no ticker. UIs that draw "NIGHT"
    /// themselves should use this; [`Display`] still includes the ticker.
    pub fn decimal_string(self) -> String {
        let whole = self.0 / DARKS_PER_NIGHT;
        let frac = self.0 % DARKS_PER_NIGHT;
        format!("{whole}.{frac:08}")
    }
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {TICKER}", self.decimal_string())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Hash256(pub [u8; 32]);

impl Hash256 {
    pub const ZERO: Self = Self([0u8; 32]);

    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(s: &str) -> Result<Self, TypesError> {
        let bytes = hex::decode(s).map_err(|_| TypesError::InvalidHex)?;
        if bytes.len() != 32 {
            return Err(TypesError::InvalidHashLength);
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        Ok(Self(arr))
    }

    /// Leading zero bits (MSB first) — used by Nighthash difficulty.
    pub fn leading_zero_bits(self) -> u32 {
        let mut bits = 0u32;
        for byte in self.0 {
            if byte == 0 {
                bits += 8;
            } else {
                bits += byte.leading_zeros();
                break;
            }
        }
        bits
    }
}

impl fmt::Display for Hash256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Height(pub u64);

impl Height {
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GenesisConfig {
    pub network: NetworkId,
    pub chain_name: String,
    pub coin_name: String,
    pub ticker: String,
    pub allocations: Vec<GenesisAllocation>,
    pub protocol_version: u32,
    pub max_supply_night: u64,
    pub initial_reward_night: u64,
    pub halving_interval: u64,
}

impl GenesisConfig {
    pub fn fair_launch(network: NetworkId) -> Self {
        Self {
            network,
            chain_name: PROTOCOL_NAME.to_string(),
            coin_name: COIN_NAME.to_string(),
            ticker: TICKER.to_string(),
            allocations: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            max_supply_night: MAX_SUPPLY_NIGHT,
            initial_reward_night: INITIAL_BLOCK_REWARD_NIGHT,
            halving_interval: HALVING_INTERVAL_BLOCKS,
        }
    }

    pub fn assert_fair(&self) -> Result<(), TypesError> {
        if !self.allocations.is_empty() {
            return Err(TypesError::PremineForbidden {
                count: self.allocations.len(),
            });
        }
        if self.coin_name != COIN_NAME || self.ticker != TICKER {
            return Err(TypesError::IdentityMismatch);
        }
        if self.max_supply_night != MAX_SUPPLY_NIGHT {
            return Err(TypesError::SupplyMismatch);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GenesisAllocation {
    pub label: String,
    pub amount: Amount,
}

#[derive(Debug, thiserror::Error)]
pub enum TypesError {
    #[error("invalid hex")]
    InvalidHex,
    #[error("hash must be 32 bytes")]
    InvalidHashLength,
    #[error("fair launch violated: {count} genesis allocation(s)")]
    PremineForbidden { count: usize },
    #[error("coin identity mismatch")]
    IdentityMismatch,
    #[error("max supply mismatch")]
    SupplyMismatch,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometric_cap() {
        assert_eq!(
            2 * INITIAL_BLOCK_REWARD_NIGHT * HALVING_INTERVAL_BLOCKS,
            MAX_SUPPLY_NIGHT
        );
    }

    #[test]
    fn fair_genesis() {
        let g = GenesisConfig::fair_launch(NetworkId::Devnet);
        assert!(g.assert_fair().is_ok());
    }

    /// Mainnet must ship a seed. Without one a fresh install finds nobody,
    /// mines a private fork, and loses the work when it eventually connects —
    /// which is a worse failure than not starting at all, because it looks
    /// like it is working.
    #[test]
    fn mainnet_ships_a_seed_node() {
        assert!(
            !NetworkId::Mainnet.seed_nodes().is_empty(),
            "mainnet has no seed node; new nodes cannot discover the network"
        );
    }

    /// Each seed is `host:port` with the port this network actually listens on.
    /// A typo here is silent: the dial fails, it is logged once, and nobody
    /// notices until someone reports that syncing does not work.
    #[test]
    fn seed_nodes_are_well_formed() {
        for network in [NetworkId::Mainnet, NetworkId::Testnet, NetworkId::Devnet] {
            for seed in network.seed_nodes() {
                let (host, port) = seed
                    .rsplit_once(':')
                    .unwrap_or_else(|| panic!("seed {seed:?} is missing a port"));

                assert!(!host.is_empty(), "seed {seed:?} has an empty host");
                assert!(
                    !host.contains('/') && !host.contains(' '),
                    "seed {seed:?} host looks like a URL, not host:port"
                );

                let port: u16 = port
                    .parse()
                    .unwrap_or_else(|_| panic!("seed {seed:?} has a non-numeric port"));
                assert_eq!(
                    port,
                    network.default_p2p_port(),
                    "seed {seed:?} does not use the {network:?} P2P port"
                );
            }
        }
    }
}
