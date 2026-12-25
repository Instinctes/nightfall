//! What a peer nobody chose can cost us: memory, a slot, the node lock, or the
//! time a miner is not mining. A seed has many of them, old and stuck ones
//! included, and none has proven anything.

use super::*;

const INVALID: ForkOutcome = ForkOutcome::Invalid;
const UNANSWERED: ForkOutcome = ForkOutcome::Unresolved;
const LEFT_US_BEHIND: ForkOutcome = ForkOutcome::TooDeep {
    first: 2,
    heavier: true,
};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A node on `port`, ready for connections.
fn listening(tag: &str, blocks: u64) -> (Lab, u16) {
    let port = free_port();
    let lab = Lab::connecting_to(tag, blocks, &format!("127.0.0.1:{port}"), vec![]);
    (lab, port)
}

/// A client that shook hands and from there on says what it likes.
fn stranger(port: u16, height: u64) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut s = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < deadline, "{e}"),
        }
        thread::sleep(Duration::from_millis(50));
    };
    let genesis = Chain::new_fair(NetworkId::Devnet).unwrap().genesis_hash;
    let tip = Hash256([1; 32]);
    handshake(&mut s, NetworkId::Devnet, genesis, height, tip, 0, false, 0).unwrap();
    s
}

fn status(height: u64, tip: &str) -> PeerMsg {
    PeerMsg::Status {
        height,
        tip: tip.into(),
        bits: 0,
        peers: 0,
        mempool: 0,
    }
}

fn wait_for(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !ok() {
        assert!(Instant::now() < deadline, "not within {secs} s: {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the node has hung up on `s`.
fn hung_up(s: &mut TcpStream) -> bool {
    use std::io::Read;
    s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    let mut buf = [0u8; 4_096];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset) => return true,
            Err(_) => return false,
        }
    }
}

/// A branch whose headers follow every rule that can be checked without
/// hashing. Only its first block has real proof of work.
struct Crafted {
    base: Chain,
    first: u64,
    headers: Vec<BlockHeader>,
    body: nightfall_ledger::BlockBody,
    served: usize,
}

impl Crafted {
    fn new(lab: &Lab, first: u64, count: u64, outputs: usize, payload: usize) -> Self {
        let base = lab.with(|g| g.chain.clone());
        let template = &base.blocks[first as usize - 1];
        let mut body = template.body.clone();
        let mut output = body.outputs[0].clone();
        output.payload = vec![7; payload];
        body.outputs = vec![output; outputs];
        let mut rules = Chain::new_fair(NetworkId::Devnet).unwrap();
        rules.headers = base.headers[..first as usize].to_vec();
        let mut headers: Vec<BlockHeader> = Vec::new();
        let start = template.header.timestamp_unix;
        let spacing = ((now_unix() - start) / count).clamp(1, 15);
        for i in 0..count {
            let mut block = template.clone();
            block.body = body.clone();
            block.header.height = nightfall_types::Height(first + i);
            block.header.prev_hash = rules.tip_hash();
            block.header.difficulty = rules.next_difficulty();
            block.header.timestamp_unix = start + (i + 1) * spacing;
            block.header.body_root = body.hash();
            if i == 0 {
                while !block.pow_is_valid(rules.pow_params()) {
                    block.header.nonce += 1;
                }
            }
            rules
                .headers
                .push(nightfall_consensus::CompactHeader::from_block(&block));
            headers.push(block.header);
        }
        Self {
            base,
            first,
            headers,
            body,
            served: 0,
        }
    }

    fn judged_by(&mut self, lab: &Lab, limit: Duration) -> ForkOutcome {
        let height = self.first + self.headers.len() as u64 - 1;
        let tip = self.headers.last().unwrap().hash().to_hex();
        let node = lab.node.shared();
        judge_fork(
            &node,
            self,
            height,
            &tip,
            "test",
            limit,
            &Shutdown::default(),
        )
        .unwrap()
    }
}

impl BlockSource for Crafted {
    fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>> {
        if from < self.first {
            return Ok(self.base.blocks_from(from, 1));
        }
        let Some(header) = self.headers.get((from - self.first) as usize) else {
            return Ok(Vec::new());
        };
        // Single blocks are the search for the split.
        self.served += usize::from(limit > 1);
        Ok(vec![Block {
            header: header.clone(),
            body: self.body.clone(),
        }])
    }
}

// -------------------------------------------------------------- memory ---

#[test]
fn a_flood_during_a_comparison_ends_the_comparison() {
    let (lab, port) = listening("flood", 4);
    let mut s = stranger(port, 3);
    write_msg(&mut s, &status(3, "00")).unwrap();
    wait_for("comparison started", 10, || {
        lab.with(|g| !g.forks.running.is_empty())
    });
    // Never answers what it is asked, but sends five megabytes of something
    // that has to be handled later.
    let mut block = lab.with(|g| g.chain.blocks[0].clone());
    block.body.outputs[0].payload = vec![7; 1 << 20];
    let tx = Transaction {
        version: 1,
        inputs: block.body.inputs,
        outputs: block.body.outputs,
        kernels: block.body.kernels,
        stealth_offset: None,
        kernel_offset: None,
    };
    for _ in 0..5 {
        if write_msg(&mut s, &PeerMsg::Tx { tx: tx.clone() }).is_err() {
            break;
        }
    }
    wait_for("comparison given up", 30, || {
        lab.with(|g| g.forks.running.is_empty())
    });
}

#[test]
fn oversized_blocks_are_refused_at_the_first_one() {
    // One megabyte in a field the size estimate did not look at.
    let lab = Lab::new("oversized", 60);
    let mut peer = Crafted::new(&lab, 45, 40, 1, 1 << 20);
    assert_eq!(peer.judged_by(&lab, Duration::from_secs(60)), INVALID);
    assert_eq!(peer.served, 1, "blocks read");
}

#[test]
fn the_size_estimate_counts_the_payload() {
    let lab = Lab::new("payload", 2);
    let mut block = lab.with(|g| g.chain.blocks[1].clone());
    let ordinary = approx_wire_bytes(&block);
    block.body.outputs[0].payload = vec![255; 1 << 20];
    let real = serde_json::to_vec(&block).unwrap().len();
    assert!(approx_wire_bytes(&block) >= real);
    assert!(ordinary < 10_000, "{ordinary}");
}

#[test]
fn a_branch_cut_off_by_our_limit_is_not_called_lighter() {
    // 55 blocks of ours against 100 of theirs, but theirs are full, and only
    // some of them may be held in memory.
    let lab = Lab::new("cutoff", 60);
    let mut peer = Crafted::new(&lab, 5, 100, 600, 100);
    assert_eq!(peer.judged_by(&lab, Duration::from_secs(60)), UNANSWERED);
    assert!(peer.served < 55, "read {} full blocks", peer.served);
}

#[test]
fn what_a_stranger_says_about_itself_is_not_kept_at_any_length() {
    let (lab, port) = listening("lengths", 4);
    let genesis = lab.with(|g| g.chain.genesis_hash.to_hex());
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let hello = PeerMsg::Hello {
        wire: nightfall_types::WIRE_VERSION,
        network: NetworkId::Devnet,
        genesis,
        height: 3,
        tip: "00".into(),
        agent: "x".repeat(32 << 10),
        listen_port: 9,
        pruned: false,
        first_height: 0,
        compact: false,
    };
    write_msg(&mut s, &hello).unwrap();
    wait_for("hello handled", 10, || {
        lab.with(|g| !g.peer_agents.is_empty())
    });
    lab.with(|g| assert!(g.peer_agents.values().all(|a| a.len() <= 64)));

    // The last reported tip stays in memory for as long as the session does.
    write_msg(&mut s, &status(3, &"0".repeat(32 << 10))).unwrap();
    wait_for("hung up", 10, || hung_up(&mut s));
}

// ------------------------------------------------------ slots and locks ---

#[test]
fn a_slow_peer_does_not_get_its_slot_back_at_once() {
    let mut book = ForkBook::default();
    let mut slots = HashMap::new();
    let key = "in:203.0.113.7";
    // Whatever the answer was in the end, it kept a slot for two minutes.
    for (i, outcome) in [UNANSWERED, LIGHTER, INVALID].into_iter().enumerate() {
        let start = NOW + i as u64 * 100_000;
        assert!(book.begin(&mut slots, key, false, 100, start).is_some());
        let end = start + INBOUND_CHECK_LIMIT.as_secs();
        book.finish(key, 100, outcome, end);
        for t in (0..=240).step_by(4) {
            assert!(
                book.begin(&mut slots, key, false, 1_000, end + t).is_none(),
                "{outcome:?}: compared again after {t} s"
            );
        }
    }
}

#[test]
fn showing_our_tip_does_not_forgive_an_invalid_branch() {
    let lab = Lab::new("echo", 4);
    lab.with(|g| {
        let tip = g.chain.tip_hash().to_hex();
        let mut slots = HashMap::new();
        let mut compared = 0;
        for t in (0..3_600).step_by(4) {
            let now = NOW + t;
            g.note_peer_tip("in:203.0.113.7", 3, &tip);
            let slot = g.forks.begin(&mut slots, "in:203.0.113.7", false, 3, now);
            if slot.is_some() {
                compared += 1;
                g.settle_fork_check("in:203.0.113.7", "x", 3, INVALID, now);
            }
        }
        assert!(compared <= 3, "compared {compared} times in an hour");
    });
}

#[test]
fn a_peer_that_came_back_to_our_chain_is_compared_like_any_other() {
    // The other side of the test above: a neighbour that lost a race and
    // follows us again must not wait for its next fork to be looked at.
    let lab = Lab::new("back", 4);
    lab.with(|g| {
        let tip = g.chain.tip_hash().to_hex();
        let mut slots = HashMap::new();
        for (i, outcome) in [LIGHTER, LEFT_BEHIND].into_iter().enumerate() {
            let now = NOW + i as u64 * 100_000;
            assert!(g.forks.begin(&mut slots, "p:1", true, 3, now).is_some());
            g.settle_fork_check("p:1", "p:1", 3, outcome, now);
            assert!(g.forks.discounted("p:1", 3, now + 5));
            g.note_peer_tip("p:1", 3, &tip);
            assert!(!g.forks.discounted("p:1", 3, now + 5));
            assert!(!g.forks.out_of_reach("p:1"));
            assert!(g
                .forks
                .begin(&mut slots, "p:1", true, 3, now + 16)
                .is_some());
            g.forks.finish("p:1", 3, ForkOutcome::Settled, now + 16);
        }
    });
}

#[test]
fn work_is_checked_before_anyone_has_to_wait_for_the_branch() {
    // Ten blocks of ours against twenty whose headers look right. If it took
    // the slot for reorgs to find out that the work is made up, the node lock
    // and a copy of the state would come with it.
    let lab = Lab::new("cheap", 40);
    let busy = lab.with(|g| Arc::clone(&g.reorg_in_flight));
    busy.store(true, Ordering::SeqCst);
    let mut peer = Crafted::new(&lab, 30, 20, 1, 100);
    let outcome = peer.judged_by(&lab, Duration::from_secs(3));
    busy.store(false, Ordering::SeqCst);
    assert_eq!(outcome, INVALID);
}

#[test]
fn pages_with_made_up_work_are_not_hashed_for_ever() {
    let (lab, port) = listening("pages", 4);
    let mut block = lab.with(|g| g.chain.blocks[3].clone());
    // One past the block we need, so that it cannot be seen to connect.
    block.header.height = nightfall_types::Height(5);
    block.header.prev_hash = Hash256([0xab; 32]);
    block.header.difficulty = u64::MAX;
    let mut s = stranger(port, 3);
    for _ in 0..MAX_BAD_BLOCKS_PER_PEER {
        assert!(!hung_up(&mut s));
        let blocks = vec![block.clone()];
        write_msg(&mut s, &PeerMsg::Blocks { blocks }).unwrap();
    }
    wait_for("hung up", 20, || hung_up(&mut s));
}

#[test]
fn pages_we_would_never_ask_for_are_not_hashed() {
    let lab = Lab::new("unasked", 4);
    let state = lab.node.shared();
    let block = lab.with(|g| g.chain.blocks[3].clone());
    let hashed = |height: u64, difficulty: u64| {
        let mut block = block.clone();
        block.header.height = nightfall_types::Height(height);
        block.header.difficulty = difficulty;
        precheck_ibd_page(&state, vec![block]).verdicts.len()
    };
    let difficulty = block.header.difficulty;
    assert_eq!(hashed(4 + IBD_MAX_AHEAD - 1, difficulty), 1);
    assert_eq!(hashed(4 + IBD_MAX_AHEAD, difficulty), 0, "too far ahead");
    assert_eq!(hashed(5, 0), 0, "below the difficulty floor");
}

// -------------------------------------------------------- mining holds ---

/// Fraction of six hours for which a miner on a recent tip is held up while
/// `peer` does what it does every 30 seconds.
fn held_for_six_hours(tag: &str, mut peer: impl FnMut(&mut NodeInner, u64, u64)) -> f64 {
    let lab = Lab::new(tag, 5);
    lab.with(|g| {
        let start = now_unix();
        let ours = g.our_height();
        let (mut held, mut samples) = (0, 0);
        for t in (0..6 * 3_600).step_by(30) {
            let now = start + t;
            // As on a live network: the tip is recent, an honest peer is there.
            g.chain.headers.last_mut().unwrap().timestamp_unix = now - 15;
            g.note_peer_claim("honest:1", ours, now);
            peer(g, t, now);
            samples += 1;
            if g.best_peer_height > ours || g.fork_holds_mining(now) {
                held += 1;
            }
        }
        f64::from(held) / f64::from(samples)
    })
}

#[test]
fn a_made_up_height_is_not_renewed_by_repeating_ours() {
    let held = held_for_six_hours("dips", |g, t, now| {
        if t % 540 == 0 {
            g.note_peer_claim("liar:1", 4, now);
        }
        g.note_peer_claim("liar:1", 9_999_999, now);
    });
    assert!(held < 0.05, "held for {held:.2} of the time");
}

#[test]
fn a_made_up_height_is_not_renewed_by_a_new_connection() {
    let held = held_for_six_hours("reconnects", |g, t, now| {
        if t % 540 == 0 {
            g.forget_claim_of("liar:1", now);
        }
        g.note_peer_claim("liar:1", 9_999_999, now);
    });
    assert!(held < 0.05, "held for {held:.2} of the time");
}

#[test]
fn strangers_do_not_take_turns_with_made_up_heights() {
    // Forty addresses, ten minutes each.
    let held = held_for_six_hours("turns", |g, t, now| {
        g.note_peer_claim(&format!("in:198.51.100.{}", t / 540), 9_999_999, now);
    });
    assert!(held < 0.05, "held for {held:.2} of the time");
}

#[test]
fn one_real_block_now_and_then_does_not_back_a_made_up_height() {
    let held = held_for_six_hours("alms", |g, t, now| {
        g.note_peer_claim("in:198.51.100.1", 9_999_999, now);
        if t % 540 == 0 {
            g.credit_peer("in:198.51.100.1", now);
        }
    });
    assert!(held < 0.2, "held for {held:.2} of the time");
}

#[test]
fn unconnected_blocks_do_not_hold_mining_again_after_showing_our_tip() {
    for outcome in [UNANSWERED, INVALID] {
        let held = held_for_six_hours("junk-echo", |g, t, now| {
            if t % 570 == 0 {
                let tip = g.chain.tip_hash().to_hex();
                g.settle_fork_check("p:1", "p:1", 9, outcome, now);
                g.note_peer_tip("p:1", 4, &tip);
                g.hold_for_fork("p:1", now);
            }
        });
        assert!(held < 0.1, "{outcome:?}: held for {held:.2} of the time");
    }
}

#[test]
fn a_question_stays_open_when_somebody_else_is_compared() {
    let lab = Lab::new("open", 5);
    lab.with(|g| {
        let now = now_unix();
        g.hold_for_fork("seed:1", now);
        for outcome in [LIGHTER, INVALID, LEFT_BEHIND] {
            g.settle_fork_check("other:1", "other:1", 4, outcome, now);
            assert!(g.fork_holds_mining(now), "{outcome:?} of another peer");
        }
        // Gone, and nobody left to ask.
        g.forget_claim_of("seed:1", now);
        assert!(!g.fork_holds_mining(now));
    });
}

#[test]
fn only_the_peer_that_showed_it_takes_a_dead_branch_back() {
    let lab = Lab::new("lift", 8);
    let race = ForkOutcome::Lighter {
        first: 7,
        blocks_to_win: 1,
    };
    lab.with(|g| {
        let now = now_unix();
        for back in [race, LEFT_BEHIND] {
            g.settle_fork_check("tall:1", "tall:1", 9, LEFT_US_BEHIND, now);
            assert!(g.on_dead_branch());
            // Neighbours on the same dead branch.
            g.settle_fork_check("near:1", "near:1", 7, race, now);
            g.settle_fork_check("near:2", "near:2", 7, LEFT_BEHIND, now);
            // One that sees what we see does not become the one to ask.
            g.settle_fork_check("in:9.9.9.9", "x", 9, LEFT_US_BEHIND, now);
            g.settle_fork_check("in:9.9.9.9", "x", 9, race, now);
            assert!(g.on_dead_branch());
            assert!(g.fork_holds_mining(now));
            g.settle_fork_check("tall:1", "tall:1", 9, back, now);
            assert!(!g.on_dead_branch(), "{back:?}");
            assert!(!g.fork_holds_mining(now));
        }

        // It switched to our chain. Being below the split says nothing.
        let hash = |g: &NodeInner, h| g.chain.hash_at(h).unwrap().to_hex();
        g.settle_fork_check("tall:1", "tall:1", 9, LEFT_US_BEHIND, now);
        let below = hash(g, 1);
        g.note_peer_tip("tall:1", 1, &below);
        assert!(g.on_dead_branch());
        let tip = hash(g, 7);
        g.note_peer_tip("near:1", 7, &tip);
        assert!(g.on_dead_branch());
        g.note_peer_tip("tall:1", 7, &tip);
        assert!(!g.on_dead_branch());
    });
}

// --------------------------------------------------------- pruned peers ---

/// Blocks 0..20 are shared. Ours goes on for 20 blocks, the peer's for 21, and
/// it has thrown away all but its last `keep` blocks.
fn follows_pruned_peer(tag: &str, keep: usize) {
    let (seed, port) = listening(&format!("{tag}-seed"), 1);
    let ours = Lab::new(&format!("{tag}-ours"), 40);
    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
    let shared = ours.with(|g| g.chain.blocks[..20].to_vec());
    chain.try_ingest_blocks(shared, now_unix()).unwrap();
    let miner = WalletKeys::from_seed([9; 32]).address();
    let start = chain.headers.last().unwrap().timestamp_unix;
    for i in 1..=21 {
        chain.mine_block(&miner, vec![], start + i * 10).unwrap();
    }
    chain.prune_keep(keep).unwrap();
    let tip = chain.tip_hash();
    seed.with(|g| g.chain = chain);
    ours.node.add_peer(&format!("127.0.0.1:{port}")).unwrap();
    wait_for("switched to the pruned peer's branch", 30, || {
        ours.with(|g| g.chain.tip_hash() == tip)
    });
}

#[test]
fn a_split_a_pruned_peer_can_still_show_is_resolved() {
    // Steps of 1, 2, 4.. from our tip go from block 23 straight to block 7.
    follows_pruned_peer("pruned", 25);
}

#[test]
fn a_split_right_below_what_a_pruned_peer_kept_is_resolved() {
    // Its first block is the first after the split. That is enough.
    follows_pruned_peer("edge", 21);
}

// ------------------------------------------------------------- restarts ---

fn node_in(dir: &std::path::Path) -> NodeHandle {
    let node = NodeHandle::start(NodeConfig {
        network: NetworkId::Devnet,
        datadir: dir.to_path_buf(),
        p2p_listen: "127.0.0.1:0".into(),
        rpc_listen: "127.0.0.1:0".into(),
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
    let state = node.shared();
    wait_for("chain loaded", 30, || !state.lock().unwrap().loading);
    node
}

#[test]
fn a_restart_does_not_reset_the_count_of_blocks_nobody_has() {
    let dir = std::env::temp_dir().join(format!("nf-fork-unit-count-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("confirmed-tip.json");
    let count = |node: &NodeHandle| node.shared().lock().unwrap().unconfirmed_blocks();
    let mine_alone = |node: &NodeHandle, blocks: u64| {
        let shared = node.shared();
        let mut g = shared.lock().unwrap();
        let miner = WalletKeys::from_seed([7; 32]).address();
        for _ in 0..blocks {
            let ts = now_unix().max(g.chain.median_time_past() + 1);
            g.chain.mine_block(&miner, vec![], ts).unwrap();
            g.bump_own_tip();
            g.persist().unwrap();
        }
    };

    let node = node_in(&dir);
    assert_eq!(count(&node), 0);
    mine_alone(&node, 5);
    let tip_at_3 = {
        let shared = node.shared();
        let mut g = shared.lock().unwrap();
        let hash = g.chain.hash_at(1).unwrap().to_hex();
        assert!(g.note_peer_tip("p:1", 1, &hash));
        g.persist().unwrap();
        g.chain.hash_at(3).unwrap().to_hex()
    };
    assert_eq!(count(&node), 3);
    node.shutdown().unwrap();

    // Killed without a goodbye, or shut down: the same.
    let node = node_in(&dir);
    assert_eq!(count(&node), 3);
    mine_alone(&node, 1);
    let kept = fs::read(&file).unwrap();
    node.shutdown().unwrap();

    // The chain file has to be verified again first, in the background.
    fs::write(dir.join("install-id"), "somebody else").unwrap();
    let node = node_in(&dir);
    assert_eq!(count(&node), 4);
    // A peer has them after all.
    node.shared()
        .lock()
        .unwrap()
        .note_peer_tip("p:1", 3, &tip_at_3);
    assert_eq!(count(&node), 2);
    // Blocks from somebody else on top: nothing is left to count.
    block_from_peer(&mut node.shared().lock().unwrap());
    node.shutdown().unwrap();
    let node = node_in(&dir);
    assert_eq!(count(&node), 0);
    node.shutdown().unwrap();

    // Six blocks were added by a version that does not know the file: only
    // what it said is counted, not what it cannot know about.
    fs::write(&file, &kept).unwrap();
    let node = node_in(&dir);
    assert_eq!(count(&node), 4);
    node.shutdown().unwrap();

    // Nothing in that file can keep a node from starting.
    let other_chain = br#"{"height":1,"hash":"00","tip_height":9}"#;
    let absurd = String::from_utf8(kept.clone())
        .unwrap()
        .replace("\"tip_height\":5", "\"tip_height\":18446744073709551615");
    for content in [
        &b""[..],
        b"{",
        b"\xff\xfe\x00",
        b"[]",
        other_chain,
        &[b' '; 4_096],
    ] {
        fs::write(&file, content).unwrap();
        let node = node_in(&dir);
        assert_eq!(count(&node), 0, "{:?}", String::from_utf8_lossy(content));
        node.shutdown().unwrap();
    }
    fs::write(&file, absurd).unwrap();
    node_in(&dir).shutdown().unwrap();
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    let node = node_in(&dir);
    assert_eq!(count(&node), 0);
    mine_alone(&node, 1);
    node.shutdown().unwrap();
    let _ = fs::remove_dir_all(&dir);
}
