use super::*;
use nightfall_crypto::WalletKeys;

mod limits;
mod strangers;

const NOW: u64 = 1_800_000_000;
const LIGHTER: ForkOutcome = ForkOutcome::Lighter {
    first: 90,
    blocks_to_win: 5,
};
const LEFT_BEHIND: ForkOutcome = ForkOutcome::TooDeep {
    first: 10,
    heavier: false,
};

struct Lab {
    node: NodeHandle,
    dir: PathBuf,
}

impl Lab {
    /// A real node holding `blocks` blocks, the last one a few seconds old.
    fn new(tag: &str, blocks: u64) -> Self {
        Self::connecting_to(tag, blocks, "127.0.0.1:0", vec![])
    }

    fn connecting_to(tag: &str, blocks: u64, listen: &str, connect: Vec<String>) -> Self {
        let dir = std::env::temp_dir().join(format!("nf-fork-unit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let node = NodeHandle::start(NodeConfig {
            network: NetworkId::Devnet,
            datadir: dir.clone(),
            p2p_listen: listen.into(),
            rpc_listen: "127.0.0.1:0".into(),
            connect,
            mine: false,
            miner: None,
            proxy: Some("off".into()),
            mobile_listen: None,
            peers_url: Some("off".into()),
            introducer: false,
            prune: false,
        })
        .unwrap();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        let miner = WalletKeys::from_seed([7; 32]).address();
        for i in 0..blocks {
            let ts = now_unix() - (blocks - i) * 15;
            chain.mine_block(&miner, vec![], ts).unwrap();
        }
        {
            let shared = node.shared();
            let mut g = shared.lock().unwrap();
            g.chain = chain;
            g.confirmed_height = blocks.saturating_sub(1);
        }
        Self { node, dir }
    }

    fn with<R>(&self, f: impl FnOnce(&mut NodeInner) -> R) -> R {
        let shared = self.node.shared();
        let mut g = shared.lock().unwrap();
        f(&mut g)
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.node.shutdown();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Mine one block on the node's chain as if a peer had sent it.
fn block_from_peer(g: &mut NodeInner) {
    let miner = WalletKeys::from_seed([8; 32]).address();
    let ts = now_unix().max(g.chain.median_time_past() + 1);
    g.chain.mine_block(&miner, vec![], ts).unwrap();
    g.bump_tip();
}

// ------------------------------------------------------------- refetches ---

/// How often a peer whose claim never changes is compared in `secs` seconds,
/// asked at every status message.
fn comparisons(outcome: ForkOutcome, secs: u64) -> usize {
    let mut book = ForkBook::default();
    let mut slots = HashMap::new();
    let mut n = 0;
    for t in (0..secs).step_by(4) {
        if book
            .begin(&mut slots, "162.19.84.16:17891", true, 720_001, NOW + t)
            .is_some()
        {
            n += 1;
            book.finish("162.19.84.16:17891", 720_001, outcome, NOW + t);
        }
    }
    n
}

#[test]
fn a_peer_stuck_on_an_old_branch_is_not_fetched_over_and_over() {
    // One seed fetched from such a peer 10,303 times in 2.5 days.
    let days = 60 * 60 * 24 * 5 / 2;
    assert!(comparisons(LEFT_BEHIND, days) <= 65);
    assert!(comparisons(ForkOutcome::Invalid, days) <= 65);
    // A lighter branch is looked at a little more often: it can still win.
    assert!(comparisons(LIGHTER, days) <= 370);
}

#[test]
fn a_lighter_branch_is_compared_again_once_it_can_have_overtaken_us() {
    let mut book = ForkBook::default();
    let mut slots = HashMap::new();
    assert!(book.begin(&mut slots, "p:1", true, 100, NOW).is_some());
    for i in 0..3 {
        book.finish("p:1", 100, LIGHTER, NOW + i);
    }
    let now = NOW + 10;
    assert!(book.discounted("p:1", 104, now), "needs five more blocks");
    assert!(book.begin(&mut slots, "p:1", true, 104, now).is_none());
    assert!(!book.discounted("p:1", 105, now));
    assert!(
        book.begin(&mut slots, "p:1", true, 105, now).is_some(),
        "a branch that may be heavier must not sit out the backoff"
    );
}

#[test]
fn inbound_peers_cannot_use_up_the_room_for_the_peers_we_chose() {
    let mut book = ForkBook::default();
    let mut slots = HashMap::new();
    for i in 0..20 {
        // Never finishes: a peer that answers one byte at a time.
        book.begin(&mut slots, &format!("in:10.0.0.{i}"), false, 9, NOW);
    }
    assert_eq!(book.running.len(), MAX_INBOUND_CHECKS);
    for seed in ["seed.example:17891", "seed3.example:17891"] {
        assert!(book.begin(&mut slots, seed, true, 9, NOW).is_some());
        assert!(
            book.begin(&mut slots, seed, true, 9, NOW + 60).is_none(),
            "one comparison per peer at a time"
        );
    }
}

#[test]
fn a_refused_second_connection_is_followed_by_the_live_session() {
    let mut book = ForkBook::default();
    let mut slots = HashMap::new();
    assert_eq!(book.begin(&mut slots, "s:1", true, 9, NOW), Some(false));
    book.finish("s:1", 9, ForkOutcome::Unresolved, NOW);
    assert_eq!(book.begin(&mut slots, "s:1", true, 9, NOW + 16), Some(true));
}

#[test]
fn a_new_source_port_is_not_a_new_peer() {
    assert_eq!(
        peer_key("in:203.0.113.7:50000"),
        peer_key("in:203.0.113.7:50001")
    );
    assert_ne!(peer_key("in:127.0.0.1:50000"), peer_key("in:127.0.0.1:2"));
    assert_eq!(peer_key("out:seed.example:17891"), "seed.example:17891");
}

#[test]
fn the_record_table_is_bounded() {
    let mut book = ForkBook::default();
    for i in 0..MAX_FORK_RECORDS + 50 {
        book.finish(&format!("p:{i}"), 1, ForkOutcome::Invalid, NOW);
    }
    assert_eq!(book.records.len(), MAX_FORK_RECORDS);
}

// ---------------------------------------------------------- mining holds ---

/// Audit NF-H-03 on a network that is alive. One peer repeats a made-up
/// height; honest peers keep delivering blocks. 2.0.2 measured "nothing
/// arrived" with one clock for all peers, so every honest block restarted it
/// and the miner waited for as long as the liar talked.
#[test]
fn a_made_up_height_stops_counting_although_honest_blocks_keep_coming() {
    let lab = Lab::new("liar", 3);
    lab.with(|g| {
        let start = now_unix();
        for minute in 0..12 {
            let now = start + minute * 60;
            block_from_peer(g);
            let ours = g.our_height();
            g.note_peer_claim("honest:1", ours, now);
            g.note_peer_claim("liar:1", 9_999_999, now);
            g.credit_peer("honest:1", now);
            let held = g.best_peer_height > ours;
            assert_eq!(
                held,
                minute * 60 <= MAX_CATCHUP_WAIT_SECS,
                "minute {minute}: believed for one window, not longer"
            );
        }
    });
}

#[test]
fn a_peer_that_delivers_is_believed_for_as_long_as_it_takes() {
    let lab = Lab::new("sync", 3);
    lab.with(|g| {
        let start = now_unix();
        for minute in 0..30 {
            let now = start + minute * 60;
            g.note_peer_claim("seed:1", 5_000, now);
            assert_eq!(g.best_peer_height, 5_000, "minute {minute}");
            g.credit_peer("seed:1", now);
        }
    });
}

#[test]
fn on_an_old_tip_a_peer_ahead_is_always_believed() {
    // Really behind: mining there, at the difficulty of the past, is how a
    // node forked itself off 196,000 blocks back.
    let lab = Lab::new("oldtip", 3);
    lab.with(|g| {
        let start = now_unix() + 2 * RECENT_TIP_SECS;
        for minute in 0..30 {
            g.note_peer_claim("seed:1", 5_000, start + minute * 60);
            assert_eq!(g.best_peer_height, 5_000, "minute {minute}");
        }
    });
}

#[test]
fn a_lighter_or_stuck_peer_is_no_reason_to_wait() {
    let lab = Lab::new("lighter", 5);
    lab.with(|g| {
        let now = now_unix();
        g.note_peer_claim("tall:1", 50, now);
        g.hold_for_fork("tall:1", now);
        assert!(g.fork_holds_mining(now), "held until compared");
        let lighter = ForkOutcome::Lighter {
            first: 2,
            blocks_to_win: 100,
        };
        g.settle_fork_check("tall:1", "tall:1", 50, lighter, now);
        assert!(!g.stalled_on_fork.load(Ordering::SeqCst));
        assert!(!g.fork_holds_mining(now));
        assert_eq!(
            g.best_peer_height, 4,
            "its height counts as ours, not above"
        );

        // A peer left behind on an old branch does not even prove that we are
        // connected to the network.
        g.forget_peer_claims();
        g.settle_fork_check("stuck:1", "stuck:1", 3, LEFT_BEHIND, now);
        g.note_peer_claim("stuck:1", 3, now);
        assert_eq!(g.best_peer_seen, 0);
    });
}

#[test]
fn unconnected_blocks_from_a_silent_peer_hold_mining_for_a_while_only() {
    let lab = Lab::new("junk", 5);
    lab.with(|g| {
        let now = now_unix();
        g.hold_for_fork("junk:1", now);
        assert!(g.fork_holds_mining(now + MAX_CATCHUP_WAIT_SECS));
        // More of the same does not restart the clock...
        g.hold_for_fork("junk:1", now + 500);
        assert!(!g.fork_holds_mining(now + MAX_CATCHUP_WAIT_SECS + 1));
        // ...and a peer that cannot be compared three times in a row does not
        // get another one after the next honest block.
        for _ in 0..UNRESOLVED_LIMIT {
            g.settle_fork_check("junk:1", "junk:1", 9, ForkOutcome::Unresolved, now);
        }
        block_from_peer(g);
        g.hold_for_fork("junk:1", now + 700);
        assert!(!g.fork_holds_mining(now + 701));
        // Others still can.
        g.hold_for_fork("seed:1", now + 702);
        assert!(g.fork_holds_mining(now + 703));
    });
}

#[test]
fn the_hold_ends_when_the_other_side_comes_over_to_us() {
    let lab = Lab::new("over", 5);
    lab.with(|g| {
        let now = now_unix();
        let tip = g.chain.tip_hash().to_hex();
        g.hold_for_fork("p:1", now);
        g.note_peer_tip("other:1", 4, &tip);
        assert!(g.fork_holds_mining(now), "that was a different peer");
        g.note_peer_tip("p:1", 4, &tip);
        assert!(!g.fork_holds_mining(now));

        g.hold_for_fork("p:1", now);
        g.settle_fork_check("p:1", "p:1", 4, ForkOutcome::Settled, now);
        assert!(!g.stalled_on_fork.load(Ordering::SeqCst));
    });
}

#[test]
fn the_height_of_a_closed_connection_is_dropped_if_others_remain() {
    let lab = Lab::new("closed", 5);
    lab.with(|g| {
        let now = now_unix();
        g.note_peer_claim("gone:1", 40, now);
        g.forget_claim_of("gone:1", now);
        assert_eq!(g.best_peer_height, 40, "nobody else to ask: keep waiting");
        g.note_peer_claim("here:1", 4, now);
        g.forget_claim_of("gone:1", now);
        assert_eq!(g.best_peer_height, 4);
    });
}

#[test]
fn a_dead_branch_stays_reported_when_other_nodes_extend_it() {
    let lab = Lab::new("dead", 8);
    lab.with(|g| {
        let now = now_unix();
        let heavier = ForkOutcome::TooDeep {
            first: 2,
            heavier: true,
        };
        g.settle_fork_check("seed:1", "seed:1", 9, heavier, now);
        assert!(g.on_dead_branch());
        assert_eq!(g.fork_rewind.load(Ordering::SeqCst), 6);
        assert!(g.fork_holds_mining(now + 10 * MAX_CATCHUP_WAIT_SECS));
        // Someone on the same dead branch sends the next block. Until 2.0.2
        // any applied block cleared the flags.
        block_from_peer(g);
        assert!(g.on_dead_branch());
        assert!(g.stalled_on_fork.load(Ordering::SeqCst));
        assert_eq!(g.fork_rewind.load(Ordering::SeqCst), 7);
        // Off the branch: over.
        g.chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        g.bump_tip();
        assert!(!g.on_dead_branch());
        assert!(!g.stalled_on_fork.load(Ordering::SeqCst));
    });
}

#[test]
fn one_peer_with_a_heavier_private_chain_does_not_stop_a_healthy_node() {
    assert!(dead_branch_is_ours(true, false));
    assert!(
        dead_branch_is_ours(true, true),
        "a seed is on the other side"
    );
    assert!(dead_branch_is_ours(false, false), "nobody vouches for us");
    assert!(!dead_branch_is_ours(false, true));

    let lab = Lab::new("private", 8);
    lab.with(|g| {
        let now = now_unix();
        let heavier = ForkOutcome::TooDeep {
            first: 2,
            heavier: true,
        };
        g.seed_agreed(now);
        g.note_peer_claim("big:1", 5_000, now);
        g.hold_for_fork("big:1", now);
        g.settle_fork_check("big:1", "big:1", 5_000, heavier, now);
        assert!(!g.on_dead_branch());
        assert!(!g.fork_holds_mining(now));
        assert_eq!(g.best_peer_height, 7, "nothing there to wait for");

        // Not heard from a seed for a while: believed.
        let later = now + PEER_HEIGHT_TTL_SECS + 1;
        g.settle_fork_check("big:1", "big:1", 5_000, heavier, later);
        assert!(g.on_dead_branch());
        // The seed is back, on our chain.
        g.seed_agreed(later + 5);
        assert!(!g.on_dead_branch());
        assert!(!g.fork_holds_mining(later + 5));
    });
}

#[test]
fn a_node_does_not_dig_itself_in_too_deep_to_return() {
    const { assert!(SOLO_RUN_LIMIT + 50 <= MAX_REORG_DEPTH as u64) };
    let full = SOLO_RUN_LIMIT;
    // Cut off from everyone.
    assert!(!solo_run_over(true, full - 1, false, false));
    assert!(solo_run_over(true, full, false, false));
    // Connected, but the peers are on another branch.
    assert!(solo_run_over(true, full, true, true));
    // A peer that only talks must not stop a miner (audit NF-H-03).
    assert!(!solo_run_over(true, 10 * full, true, false));
    // One machine running its own test network.
    assert!(!solo_run_over(false, 10 * full, false, false));
}

#[test]
fn blocks_count_as_confirmed_when_a_peer_reports_them() {
    let lab = Lab::new("confirm", 3);
    lab.with(|g| {
        let miner = WalletKeys::from_seed([7; 32]).address();
        for _ in 0..4 {
            let ts = now_unix().max(g.chain.median_time_past() + 1);
            g.chain.mine_block(&miner, vec![], ts).unwrap();
            g.bump_own_tip();
        }
        assert_eq!(g.unconfirmed_blocks(), 4);
        let at_4 = g.chain.hash_at(4).unwrap().to_hex();
        assert!(
            !g.note_peer_tip("p:1", 5, &at_4),
            "right block, wrong height"
        );
        assert_eq!(g.unconfirmed_blocks(), 4);
        assert!(g.note_peer_tip("p:1", 4, &at_4));
        assert_eq!(g.unconfirmed_blocks(), 2);
    });
}

// ------------------------------------------------- catching up and dialling ---

#[test]
fn blocks_found_between_two_sessions_are_handed_over() {
    let lab = Lab::new("missed", 6);
    let state = lab.node.shared();
    let hash = |h| lab.with(|g| g.chain.hash_at(h).unwrap().to_hex());
    let genesis = lab.with(|g| g.chain.genesis_hash.to_hex());
    // The peer has blocks 0..=3 of ours. Until 2.0.2 nothing was sent.
    assert_eq!(missed_blocks_from(&state, "p:1", 3, &hash(3)), Some(4));
    // Same tip: nothing missed. Another branch: not theirs to append.
    assert_eq!(missed_blocks_from(&state, "p:1", 5, &hash(5)), None);
    assert_eq!(missed_blocks_from(&state, "p:1", 3, &hash(2)), None);
    // A node without any block starts at block 0.
    assert_eq!(missed_blocks_from(&state, "p:1", 0, &genesis), Some(0));
}

#[test]
fn a_page_that_cannot_connect_is_not_hashed() {
    // Audit NF-H-02, on the page path: a made-up parent must not buy a hash.
    let lab = Lab::new("page", 4);
    let state = lab.node.shared();
    let mut block = lab.with(|g| g.chain.blocks[3].clone());
    block.header.height = nightfall_types::Height(4);
    block.header.prev_hash = Hash256([0xab; 32]);
    let page = precheck_ibd_page(&state, vec![block.clone()]);
    assert!(page.verdicts.is_empty(), "hashed a block with no parent");
    block.header.prev_hash = lab.with(|g| g.chain.tip_hash());
    let page = precheck_ibd_page(&state, vec![block]);
    assert_eq!(page.verdicts.len(), 1);
}

#[test]
fn a_node_stops_dialling_itself() {
    // A seed is in its own seed list. It dialled itself every two seconds and
    // logged every attempt.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let me = format!("127.0.0.1:{port}");
    let lab = Lab::connecting_to("self", 1, &me, vec![me.clone()]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while lab.with(|g| g.self_addrs.is_empty()) {
        assert!(Instant::now() < deadline, "never noticed the self-dial");
        thread::sleep(Duration::from_millis(50));
    }
    let state = lab.node.shared();
    assert!(!outbound_targets(&state).contains(&me));
    let until = lab.with(|g| g.self_addrs[&me]);
    thread::sleep(Duration::from_secs(5));
    assert_eq!(
        lab.with(|g| g.self_addrs[&me]),
        until,
        "dialled itself again within seconds"
    );

    // Looked at again hours later, in case the name moved; logged once.
    let mut addrs = HashMap::new();
    assert!(note_self_addr(&mut addrs, &me, NOW));
    assert!(!note_self_addr(&mut addrs, &me, NOW + SELF_DIAL_RETRY_SECS));
    lab.with(|g| g.self_addrs.insert(me.clone(), now_unix()));
    assert!(outbound_targets(&state).contains(&me));
}

// ------------------------------------------------------------- judging ---

/// A peer that answers from memory and counts the blocks it hands out.
struct FakePeer {
    chain: Chain,
    served: usize,
    fail_from: Option<u64>,
}

impl BlockSource for FakePeer {
    fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>> {
        if self.fail_from.is_some_and(|h| from >= h) {
            return Err(std::io::ErrorKind::ConnectionReset.into());
        }
        let page = self.chain.blocks_from(from, limit);
        self.served += page.len();
        Ok(page)
    }
}

fn branch(blocks: u64, seed: u8, spacing: u64) -> Chain {
    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
    let miner = WalletKeys::from_seed([seed; 32]).address();
    for i in 0..blocks {
        let ts = now_unix() - (blocks - i) * spacing;
        chain.mine_block(&miner, vec![], ts).unwrap();
    }
    chain
}

fn judge(lab: &Lab, peer: &mut FakePeer) -> anyhow::Result<ForkOutcome> {
    let height = peer.chain.tip_height().unwrap().0;
    let tip = peer.chain.tip_hash().to_hex();
    let limit = Duration::from_secs(60);
    judge_fork(
        &lab.node.shared(),
        peer,
        height,
        &tip,
        "test",
        limit,
        &Shutdown::default(),
    )
}

#[test]
fn a_long_dead_branch_is_recognised_without_reading_it() {
    let lab = Lab::new("estimate", 5);
    // Ours stands for a chain with far more work than the peer's.
    lab.with(|g| {
        let ours = branch(5, 1, 15);
        g.chain = ours;
        for h in &mut g.chain.headers {
            h.difficulty = 1_000_000;
        }
    });
    let mut peer = FakePeer {
        chain: branch(300, 2, 15),
        served: 0,
        fail_from: None,
    };
    let outcome = judge(&lab, &mut peer).unwrap();
    assert_eq!(
        outcome,
        ForkOutcome::TooDeep {
            first: 0,
            heavier: false
        }
    );
    assert!(peer.served < 40, "read {} blocks", peer.served);
}

#[test]
fn a_lost_connection_is_not_a_dead_branch() {
    let lab = Lab::new("lost", 6);
    let mut peer = FakePeer {
        chain: branch(9, 2, 15),
        served: 0,
        fail_from: Some(0),
    };
    assert!(judge(&lab, &mut peer).is_err());
    lab.with(|g| assert!(!g.on_dead_branch()));
}

#[test]
fn made_up_work_does_not_declare_us_dead() {
    // No common block, so nothing can be rewound and only samples speak for
    // the peer: one block that claims more work than our whole chain.
    let lab = Lab::new("fakework", 6);
    let mut chain = branch(2, 2, 15);
    let last = chain.blocks.last_mut().unwrap();
    last.header.difficulty = u64::MAX;
    let hash = last.hash();
    chain.headers.last_mut().unwrap().hash = hash;
    let mut peer = FakePeer {
        chain,
        served: 0,
        fail_from: None,
    };
    assert_eq!(judge(&lab, &mut peer).unwrap(), ForkOutcome::Invalid);
}

#[test]
fn a_peer_that_lets_us_wait_does_not_hold_the_reorg_slot() {
    // Until 2.0.2 the only slot for reorgs was taken before the download, so
    // one slow peer kept every other branch out and mining on hold.
    struct Slow(FakePeer, SharedState);
    impl BlockSource for Slow {
        fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>> {
            let busy = self
                .1
                .lock()
                .unwrap()
                .reorg_in_flight
                .load(Ordering::SeqCst);
            assert!(!busy, "slot taken while waiting for the peer");
            self.0.blocks(from, limit)
        }
    }
    let lab = Lab::new("slot", 4);
    // Shares our first three blocks, then goes its own, longer way.
    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
    lab.with(|g| {
        let shared = g.chain.blocks[..3].to_vec();
        assert_eq!(chain.try_ingest_blocks(shared, now_unix()).unwrap(), 3);
    });
    let miner = WalletKeys::from_seed([9; 32]).address();
    for i in 0..3 {
        let ts = now_unix() - 10 + i;
        chain.mine_block(&miner, vec![], ts).unwrap();
    }
    let tip = chain.tip_hash().to_hex();
    let fake = FakePeer {
        chain,
        served: 0,
        fail_from: None,
    };
    let mut peer = Slow(fake, lab.node.shared());
    let outcome = judge_fork(
        &lab.node.shared(),
        &mut peer,
        5,
        &tip,
        "test",
        Duration::from_secs(60),
        &Shutdown::default(),
    );
    assert_eq!(outcome.unwrap(), ForkOutcome::Settled);
    lab.with(|g| assert_eq!(g.chain.tip_hash().to_hex(), tip));
}

#[test]
fn the_tip_stands_still_while_a_branch_is_verified() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let behind = Lab::connecting_to("frozen", 4, &format!("127.0.0.1:{port}"), vec![]);
    let ahead = Lab::new("ahead", 1);
    let mut chain = behind.with(|g| {
        let frozen = Arc::clone(&g.tip_frozen);
        std::mem::forget(TipFreeze::begin(&frozen));
        g.chain.clone()
    });
    let miner = WalletKeys::from_seed([9; 32]).address();
    chain.mine_block(&miner, vec![], now_unix()).unwrap();
    ahead.with(|g| g.chain = chain);
    ahead.node.add_peer(&format!("127.0.0.1:{port}")).unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    while behind.with(|g| g.best_peer_height) < 4 {
        assert!(Instant::now() < deadline, "never heard of the new block");
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_secs(5));
    assert_eq!(behind.with(|g| g.our_height()), 3, "moved while frozen");

    // Nothing is lost: the block is fetched once the freeze is over.
    behind.with(|g| g.tip_frozen.store(false, Ordering::SeqCst));
    let deadline = Instant::now() + Duration::from_secs(20);
    while behind.with(|g| g.our_height()) < 4 {
        assert!(Instant::now() < deadline, "never caught up");
        thread::sleep(Duration::from_millis(50));
    }
}
