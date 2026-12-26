//! A split network must find back together, or say that it cannot.
//!
//! Issue #141: Core kept leaving the seeds' chain, usually without a word. The
//! split needed no fault and no attacker. A miner behind a router found a
//! block in the second between two sessions with a seed, somebody else found
//! one too, and from then on:
//!
//! - the seed dropped every block the miner pushed, because it had never seen
//!   the first block of that branch, and
//! - it never asked for it, because chains were only compared with peers the
//!   node had dialled itself, and nobody can dial a miner behind a router.
//!
//! If the miner's branch had more work, the miner was right to stay on it. So
//! both sides kept going until the split was deeper than any node may rewind.
//!
//! Real nodes, real sockets, loopback only, Devnet, no public peers.

use nightfall_consensus::Chain;
use nightfall_crypto::WalletKeys;
use nightfall_node::{NodeConfig, NodeHandle, StatusSnap, SyncHold};
use nightfall_types::NetworkId;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "nf-fork-recovery-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Node {
    handle: NodeHandle,
    p2p: u16,
    _dir: TempDir,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Node {
    /// A node holding `chain`. Behind a router it listens on no port it could
    /// advertise, so nobody can dial it.
    fn start(chain: &Chain, behind_router: bool) -> Self {
        let dir = TempDir::new();
        let p2p = if behind_router { 0 } else { free_port() };
        let handle = NodeHandle::start(NodeConfig {
            network: NetworkId::Devnet,
            datadir: dir.0.clone(),
            p2p_listen: format!("127.0.0.1:{p2p}"),
            rpc_listen: format!("127.0.0.1:{}", free_port()),
            connect: vec![],
            mine: false,
            miner: None,
            proxy: Some("off".into()),
            mobile_listen: None,
            peers_url: Some("off".into()),
            introducer: false,
            prune: false,
        })
        .unwrap();
        {
            let shared = handle.shared();
            let mut state = shared.lock().unwrap();
            state.chain = chain.clone();
            state.persist().unwrap();
        }
        // The listener binds on its own thread.
        std::thread::sleep(Duration::from_millis(300));
        Self {
            handle,
            p2p,
            _dir: dir,
        }
    }

    fn dial(&self, other: &Node) {
        self.handle
            .add_peer(&format!("127.0.0.1:{}", other.p2p))
            .unwrap();
    }

    fn status(&self) -> StatusSnap {
        self.handle.status_snapshot().unwrap()
    }

    fn wait(&self, what: &str, secs: u64, mut ok: impl FnMut(&StatusSnap) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let s = self.status();
            if ok(&s) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: still at height {} tip {} after {secs}s (best peer {}, stalled_on_fork={}, \
                 fork_rewind={}, hold={:?})",
                s.tip_height,
                s.tip,
                s.best_peer_height,
                s.stalled_on_fork,
                s.fork_rewind,
                s.sync_hold
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn now() -> u64 {
    nightfall_storage::now_unix()
}

/// `count` blocks on top of `chain`, `spacing` seconds apart, the last one
/// `age` seconds old (negative: in the future).
fn grow(chain: &Chain, seed: u8, count: u64, spacing: u64, age: i64) -> Chain {
    let mut chain = chain.clone();
    let miner = WalletKeys::from_seed([seed; 32]).address();
    let last = now() as i64 - age;
    for i in 0..count {
        let ts = last - ((count - 1 - i) * spacing) as i64;
        chain.mine_block(&miner, vec![], ts as u64).unwrap();
    }
    chain
}

fn genesis() -> Chain {
    Chain::new_fair(NetworkId::Devnet).unwrap()
}

/// The reported split. Fails on 2.0.2: the seed stays on its lighter branch
/// for good.
#[test]
fn a_seed_adopts_the_heavier_branch_of_a_miner_nobody_can_dial() {
    let shared = grow(&genesis(), 1, 5, 15, 300);
    // What the miner found while it had no session, and everything since.
    let miners = grow(&shared, 2, 6, 15, 5);
    // What the seed got from somebody else meanwhile.
    let seeds = grow(&shared, 3, 2, 15, 5);
    assert!(miners.total_work > seeds.total_work);

    let seed = Node::start(&seeds, false);
    let miner = Node::start(&miners, true);
    miner.dial(&seed);

    let want = miners.tip_hash().to_hex();
    seed.wait("seed never adopted the heavier branch", 45, |s| {
        s.tip == want && !s.stalled_on_fork && !s.reorg_in_flight
    });
    assert_eq!(miner.status().tip, want, "the miner had the better chain");
    assert!(seed.status().supply_ok);
}

/// The mirror image: the miner's branch is taller but has less work.
#[test]
fn a_miner_leaves_its_taller_but_lighter_branch() {
    // Difficulty follows the 90-block window, so slow blocks make a branch
    // that is longer and lighter.
    let shared = grow(&genesis(), 1, 95, 15, 2_000);
    let miners = grow(&shared, 2, 30, 60, 5);
    let seeds = grow(&shared, 3, 28, 2, 5);
    assert!(miners.tip_height() > seeds.tip_height());
    assert!(miners.total_work < seeds.total_work);

    let seed = Node::start(&seeds, false);
    let miner = Node::start(&miners, true);
    miner.dial(&seed);

    let want = seeds.tip_hash().to_hex();
    miner.wait("miner never left the lighter branch", 45, |s| {
        s.tip == want && !s.stalled_on_fork && !s.reorg_in_flight
    });
    // The seed compared too, and must neither follow nor wait for the miner's
    // greater height. 2.0.2 stayed "stalled on a fork" here.
    seed.wait("seed still waits for a lighter branch", 30, |s| {
        s.tip == want && !s.stalled_on_fork && s.blocks_behind == 0
    });
}

/// A peer that is higher on a branch with less work, and stays there. Fails on
/// 2.0.2: `stalled_on_fork` never clears, which holds mining for as long as
/// such a peer is around.
#[test]
fn a_taller_peer_with_less_work_does_not_hold_us() {
    let shared = grow(&genesis(), 1, 95, 15, 2_000);
    let taller = grow(&shared, 2, 30, 60, 5);
    let heavier = grow(&shared, 3, 28, 2, 5);
    let ours = Node::start(&heavier, false);
    // An old node that never switches: it is asked, and does not ask itself.
    let peer = Node::start(&taller, false);
    ours.dial(&peer);

    let tip = heavier.tip_hash().to_hex();
    ours.wait("still held by a lighter branch", 45, |s| {
        s.live_peers > 0 && s.best_peer_height > 0 && !s.stalled_on_fork && s.blocks_behind == 0
    });
    assert_eq!(ours.status().tip, tip);
}

/// The newest block of the heavier branch is dated further ahead than this
/// node's clock allows — a slow clock here is enough. Fails on 2.0.2: the one
/// block condemned the whole branch, and the peer, for ten minutes.
#[test]
fn a_future_dated_tip_does_not_condemn_the_branch_below_it() {
    let shared = grow(&genesis(), 1, 5, 15, 300);
    let ours = grow(&shared, 2, 2, 15, 5);
    let good = grow(&shared, 3, 6, 15, 5);
    let ahead = grow(&good, 3, 1, 15, -400);

    let node = Node::start(&ours, true);
    let peer = Node::start(&ahead, false);
    node.dial(&peer);

    let want = good.tip_hash().to_hex();
    node.wait("never adopted the valid part of the branch", 45, |s| {
        s.tip == want
    });
}

/// A split that cannot be rewound. "No block in common" is the cheapest one;
/// the 500-block one, with our side taller, is the ignored test below. 2.0.2
/// never reported either: it logged "no common ancestor" at debug level.
#[test]
fn a_fork_we_cannot_leave_is_reported_and_holds_mining() {
    let ours = grow(&genesis(), 2, 6, 15, 5);
    let theirs = grow(&genesis(), 3, 7, 15, 5);
    assert!(theirs.total_work > ours.total_work);

    let node = Node::start(&ours, true);
    let peer = Node::start(&theirs, false);
    node.dial(&peer);

    node.wait("dead branch never reported", 45, |s| {
        s.stalled_on_fork && matches!(s.sync_hold, SyncHold::DeadBranch { .. })
    });
    let s = node.status();
    let tip = ours.tip_hash().to_hex();
    assert_eq!(s.tip, tip, "nothing may be adopted here");
    assert!(s.blocks_behind > 0, "mining must be held on a dead branch");
}

// About 1,200 mined blocks. Run it by name, in release:
//   cargo test --release -p nightfall-node --test fork_recovery -- --ignored
#[test]
#[ignore = "1,200 mined blocks; too slow for CI debug builds — run it by name"]
fn a_fork_deeper_than_500_blocks_is_reported_with_its_depth() {
    let shared = grow(&genesis(), 1, 95, 15, 9_000);
    let ours = grow(&shared, 2, 560, 15, 5);
    let theirs = grow(&shared, 3, 550, 13, 5);
    assert!(ours.tip_height() > theirs.tip_height(), "we are taller");
    assert!(theirs.total_work > ours.total_work, "they are heavier");

    let node = Node::start(&ours, true);
    let peer = Node::start(&theirs, false);
    node.dial(&peer);

    node.wait("deep fork never reported", 60, |s| {
        s.sync_hold == SyncHold::DeadBranch { gap: 560 }
    });
    let s = node.status();
    assert_eq!(s.fork_rewind, 560);
    assert_eq!(s.tip, ours.tip_hash().to_hex());
    assert!(s.blocks_behind > 0, "mining must be held on a dead branch");
    // The other side has more work. It has nothing to report.
    let p = peer.status();
    assert!(!matches!(p.sync_hold, SyncHold::DeadBranch { .. }));
}
