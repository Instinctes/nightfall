//! The limits a comparison keeps to, one at a time.

use super::*;
use crate::session::SessionPool;
use std::io::Write;

/// Our side of a session a stranger opened, and the stranger's socket.
fn session() -> (BufReader<TcpStream>, SessionHandle, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let theirs = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (ours, _) = listener.accept().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    let writer = ours.try_clone().unwrap();
    let sess = SessionPool::new().insert("in:203.0.113.7:9".into(), writer, false, false);
    (BufReader::new(ours), sess, theirs)
}

/// Answers the first ping after sending `before` as it is.
fn answering(mut theirs: TcpStream, before: Vec<u8>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(theirs.try_clone().unwrap());
        let Ok(PeerMsg::Ping { nonce }) = read_msg(&mut reader) else {
            panic!("expected a ping");
        };
        let _ = theirs.write_all(&before);
        let _ = write_msg(&mut theirs, &PeerMsg::Pong { nonce });
        let _ = read_msg(&mut reader);
    })
}

fn line(msg: &PeerMsg) -> Vec<u8> {
    let mut line = serde_json::to_vec(msg).unwrap();
    line.push(b'\n');
    line
}

/// Reads up to the answer to our ping. Returns how that went, whether the
/// session is still good, and what was put aside.
fn read_past(before: Vec<u8>, limit: Duration) -> (std::io::Result<()>, bool, VecDeque<PeerMsg>) {
    let (mut reader, sess, theirs) = session();
    let peer = answering(theirs, before);
    let mut parked = VecDeque::new();
    let mut source = SessionSource {
        reader: &mut reader,
        sess: &sess,
        parked: &mut parked,
        parked_bytes: 0,
        kept: KeptBlocks::default(),
        deadline: Instant::now() + limit,
        broken: false,
    };
    let result = source.settle();
    let usable = !source.broken;
    drop(reader);
    // Close our side, not only shut it down: Linux keeps taking data after a
    // shutdown until the buffer is full, and the peer would then write for ever.
    drop(sess);
    peer.join().unwrap();
    (result, usable, parked)
}

const LONG: Duration = Duration::from_secs(60);

fn tx_with_payload(bytes: usize) -> PeerMsg {
    let mut body = branch(1, 1, 15).blocks[0].body.clone();
    body.outputs[0].payload = vec![7; bytes];
    let tx = Transaction {
        version: 1,
        inputs: body.inputs,
        outputs: body.outputs,
        kernels: body.kernels,
        stealth_offset: None,
        kernel_offset: None,
    };
    PeerMsg::Tx { tx }
}

#[test]
fn only_what_has_to_be_handled_is_put_aside() {
    let long = "x".repeat(32 << 10);
    let block = branch(1, 1, 15).blocks[0].clone();
    let mut noise = Vec::new();
    for msg in [
        PeerMsg::Peers {
            addrs: vec![String::new(); 1 << 18],
        },
        PeerMsg::Error {
            message: long.clone(),
        },
        PeerMsg::GetBlock { hash: long.clone() },
        PeerMsg::InvBlock {
            hash: long.clone(),
            height: 1,
        },
        PeerMsg::Block { block },
        PeerMsg::Blocks { blocks: vec![] },
        PeerMsg::GetStatus,
        PeerMsg::GetBlocks {
            from_height: 3,
            limit: 1,
        },
    ] {
        noise.extend(line(&msg));
    }
    // Of these only the last one counts.
    for height in 0..1_000 {
        noise.extend(line(&PeerMsg::Status {
            height,
            tip: "00".into(),
            bits: 0,
            peers: 0,
            mempool: 0,
        }));
    }
    let (result, usable, parked) = read_past(noise, LONG);
    result.unwrap();
    assert!(usable);
    assert!(
        matches!(
            Vec::from(parked.clone()).as_slice(),
            [
                PeerMsg::GetStatus,
                PeerMsg::GetBlocks { from_height: 3, .. },
                PeerMsg::Status { height: 999, .. }
            ]
        ),
        "{parked:?}"
    );
}

#[test]
fn what_is_put_aside_is_bounded_in_memory_and_number() {
    let mut flood = Vec::new();
    for _ in 0..8 {
        flood.extend(line(&tx_with_payload(300 << 10)));
    }
    let (result, usable, parked) = read_past(flood, LONG);
    assert!(result.is_err());
    assert!(usable, "nothing wrong with the session itself");
    let bytes: usize = parked.iter().filter_map(parking_cost).sum();
    assert!(!parked.is_empty() && bytes <= MAX_PARKED_BYTES, "{bytes}");

    let small = line(&PeerMsg::GetPeers).repeat(MAX_PARKED + 1);
    let (result, _, parked) = read_past(small, LONG);
    assert!(result.is_err());
    assert_eq!(parked.len(), MAX_PARKED);
}

#[test]
fn the_deadline_holds_for_a_message_that_never_ends() {
    let (mut reader, sess, mut theirs) = session();
    let drip = thread::spawn(move || {
        while theirs.write_all(b" ").is_ok() {
            thread::sleep(Duration::from_millis(100));
        }
    });
    let mut parked = VecDeque::new();
    let mut source = SessionSource {
        reader: &mut reader,
        sess: &sess,
        parked: &mut parked,
        parked_bytes: 0,
        kept: KeptBlocks::default(),
        deadline: Instant::now() + Duration::from_secs(1),
        broken: false,
    };
    let started = Instant::now();
    let error = source.settle().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(source.broken, "in the middle of a message");
    let usual = reader.get_ref().read_timeout().unwrap();
    assert_eq!(usual, Some(Duration::from_secs(120)));
    sess.disconnect();
    drip.join().unwrap();
}

#[test]
fn the_deadline_holds_on_a_connection_of_our_own() {
    let (reader, _sess, mut theirs) = session();
    let mut ours = reader.get_ref().try_clone().unwrap();
    let drip = thread::spawn(move || {
        while theirs.write_all(b" ").is_ok() {
            thread::sleep(Duration::from_millis(100));
        }
    });
    let mut source = StreamSource {
        stream: &mut ours,
        kept: KeptBlocks::default(),
        deadline: Instant::now() + Duration::from_secs(1),
    };
    let started = Instant::now();
    assert!(source.blocks(0, 1).is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = ours.shutdown(std::net::Shutdown::Both);
    drip.join().unwrap();
}

#[test]
fn a_comparison_that_never_ends_does_not_keep_its_slot() {
    let mut book = ForkBook::default();
    let mut slots = HashMap::new();
    for i in 0..MAX_INBOUND_CHECKS {
        let key = format!("in:10.0.0.{i}");
        assert!(book.begin(&mut slots, &key, false, 9, NOW).is_some());
    }
    let limit = INBOUND_CHECK_LIMIT.as_secs();
    assert!(book
        .begin(&mut slots, "in:10.1.0.1", false, 9, NOW + limit)
        .is_none());
    let later = NOW + limit + CHECK_OVERDUE_SECS + 1;
    assert!(book
        .begin(&mut slots, "in:10.1.0.1", false, 9, later)
        .is_some());
}

#[test]
fn all_branches_together_stay_within_one_budget() {
    let memory = Arc::new(Mutex::new(BranchMemory::default()));
    let share = |inbound| BranchShare {
        memory: Arc::clone(&memory),
        inbound,
        held: 0,
    };
    let mib = 1 << 20;
    let mut stranger = share(true);
    assert!(stranger.grow(MAX_BRANCH_BYTES));
    assert!(!stranger.grow(1), "one branch");
    // Strangers together do not get more than their part...
    let mut second = share(true);
    assert!(!second.grow(mib));
    // ...so the peers we chose always find some.
    let mut chosen: Vec<BranchShare> = (0..2).map(|_| share(false)).collect();
    let mut held = MAX_BRANCH_BYTES;
    for share in &mut chosen {
        while share.grow(mib) {
            held += mib;
        }
    }
    assert!(held >= MAX_BRANCH_BYTES + 32 * mib);
    assert!(held <= MAX_ALL_BRANCH_BYTES);
    drop(chosen);
    drop(stranger);
    assert!(second.grow(mib));
    drop(second);
    let left = memory.lock().unwrap();
    assert_eq!((left.all, left.inbound), (0, 0));
}

#[test]
fn a_full_block_is_counted_at_about_its_size() {
    let mut block = branch(1, 1, 15).blocks[0].clone();
    let mut output = block.body.outputs[0].clone();
    output.payload = vec![7; nightfall_ledger::MAX_OUTPUT_PAYLOAD_BYTES];
    block.body.outputs = vec![output; nightfall_ledger::MAX_BLOCK_OUTPUTS_V2];
    // As it comes from the wire, with room to spare.
    let line = serde_json::to_string(&PeerMsg::Block { block }).unwrap();
    let Ok(PeerMsg::Block { mut block }) = nightfall_p2p::decode_wire_text(&line) else {
        panic!("a full block does not read back");
    };
    let read = block_memory(&block);
    trim(&mut block);
    let kept = block_memory(&block);
    assert!(kept < read);
    assert!((600 << 10..800 << 10).contains(&kept), "{kept}");
    assert!(MAX_BRANCH_BYTES / kept >= 30, "the release notes say 30");
}

#[test]
fn a_judged_branch_gives_its_memory_back() {
    let lab = Lab::new("share", 4);
    let mut peer = FakePeer {
        chain: branch(6, 2, 15),
        served: 0,
        fail_from: None,
    };
    judge(&lab, &mut peer).unwrap();
    lab.with(|g| assert_eq!(g.forks.memory.lock().unwrap().all, 0));
}

#[test]
fn a_pruned_peer_that_moves_on_while_we_ask_is_still_compared() {
    /// Has dropped more blocks than its handshake said.
    struct Moving(FakePeer, u64);
    impl BlockSource for Moving {
        fn blocks(&mut self, from: u64, limit: usize) -> std::io::Result<Vec<Block>> {
            self.0.blocks(from, limit)
        }
        fn first_kept(&self, _tip: u64) -> u64 {
            self.1
        }
    }
    let lab = Lab::new("moving", 40);
    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
    let shared = lab.with(|g| g.chain.blocks[..20].to_vec());
    chain.try_ingest_blocks(shared, now_unix()).unwrap();
    let miner = WalletKeys::from_seed([9; 32]).address();
    let start = chain.headers.last().unwrap().timestamp_unix;
    for i in 1..=21 {
        chain.mine_block(&miner, vec![], start + i * 10).unwrap();
    }
    chain.prune_keep(24).unwrap();
    assert_eq!(chain.first_height, 17);
    let tip = chain.tip_hash().to_hex();
    let ask = |said: u64, chain: Chain| {
        let fake = FakePeer {
            chain,
            served: 0,
            fail_from: None,
        };
        let state = lab.node.shared();
        first_difference(&state, &mut Moving(fake, said), 40, &tip)
    };
    assert_eq!(ask(17, chain.clone()).unwrap(), Some(20));
    assert_eq!(ask(15, chain.clone()).unwrap(), Some(20));
    // Not even the split itself is left: no answer, rather than a wrong one.
    chain.prune_keep(20).unwrap();
    assert!(ask(21, chain.clone()).is_err());
    assert!(ask(u64::MAX, chain).is_err());
}

#[test]
fn a_kept_window_moves_with_the_tip() {
    let archive = KeptBlocks::announced(0, 720_000);
    assert_eq!(archive.first_at(720_500), 0);
    let pruned = KeptBlocks::announced(719_501, 720_000);
    assert_eq!(pruned.first_at(720_000), 719_501);
    assert_eq!(pruned.first_at(720_010), 719_511);
    assert_eq!(pruned.first_at(719_990), 719_501);
    let nonsense = KeptBlocks::announced(u64::MAX, 0);
    assert_eq!(nonsense.first_at(u64::MAX), u64::MAX);
}

#[test]
fn accounts_of_waiting_time_are_bounded() {
    let lab = Lab::new("accounts", 3);
    lab.with(|g| {
        let now = now_unix();
        for i in 0..MAX_FORK_RECORDS + 50 {
            g.note_peer_claim("liar:1", 99, now);
            g.credit_peer(&format!("in:{i}"), now);
        }
        assert!(g.forks.patience.len() <= MAX_FORK_RECORDS + 1);
        assert!(g.forks.patience.contains_key("liar:1"), "still charged");
    });
}

#[test]
fn one_customer_is_one_peer_in_ipv6_too() {
    let key = |addr: &str| peer_key(&format!("in:{addr}"));
    assert_eq!(key("[2001:db8:1:2::1]:5"), key("[2001:db8:1:2:ffff::9]:6"));
    assert_ne!(key("[2001:db8:1:2::1]:5"), key("[2001:db8:1:3::1]:5"));
    assert_eq!(key("[::ffff:203.0.113.7]:5"), key("203.0.113.7:6"));
}

#[test]
fn a_failure_on_an_earlier_fork_does_not_choose_the_connection_for_the_next() {
    let mut book = ForkBook::default();
    let mut slots = HashMap::new();
    assert_eq!(book.begin(&mut slots, "s:1", true, 9, NOW), Some(false));
    book.finish("s:1", 9, ForkOutcome::Unresolved, NOW);
    book.rejoined("s:1");
    assert_eq!(
        book.begin(&mut slots, "s:1", true, 9, NOW + 16),
        Some(false)
    );
}
