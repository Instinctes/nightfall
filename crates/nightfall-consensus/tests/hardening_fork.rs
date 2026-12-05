//! The 2.0 hardening fork, on a devnet chain that crosses it (height 40).
//!
//! From the fork: block limits that always fit one network message, a
//! bounded output payload, and a UTXO root whose leaves also commit to the
//! coinbase flag. Below it, nothing changes.

use nightfall_consensus::*;
use nightfall_crypto::WalletKeys;
use nightfall_ledger::{BlockLimits, MAX_OUTPUT_PAYLOAD_BYTES};
use nightfall_types::{NetworkId, TARGET_BLOCK_TIME_SECS};

const NOW: u64 = 1_800_000_000;

fn fork_height() -> u64 {
    NetworkId::Devnet.hardening_fork_height()
}

fn mine(chain: &mut Chain, n: u64, start: u64) {
    let miner = WalletKeys::generate().address();
    for i in 0..n {
        chain
            .mine_block(&miner, vec![], NOW + (start + i) * TARGET_BLOCK_TIME_SECS)
            .unwrap();
    }
}

#[test]
fn the_fork_sits_after_the_binding_fork_on_devnet_and_far_ahead_on_mainnet() {
    let devnet = NetworkId::Devnet;
    assert!(devnet.hardening_fork_height() > devnet.binding_fork_height());
    assert_eq!(NetworkId::Mainnet.hardening_fork_height(), 720_000);
}

#[test]
fn a_chain_crosses_the_fork_and_replays_to_the_same_state() {
    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
    let h = fork_height();
    mine(&mut chain, h + 6, 0);
    chain.verify_supply().unwrap();

    // Below the fork the header root is the original scheme, from the fork
    // on it is the new one — and the two differ once coinbase outputs exist.
    let below = &chain.blocks[(h - 1) as usize];
    let above = &chain.blocks[(h + 5) as usize];
    assert!(!chain.ledger.hardening_active(below.header.height));
    assert!(chain.ledger.hardening_active(above.header.height));
    assert_eq!(chain.ledger.utxo_root(), above.header.utxo_root);
    assert_ne!(
        chain.ledger.utxos.root_with(false),
        chain.ledger.utxos.root_with(true),
        "the new leaves commit to something the old ones did not"
    );

    // Every path that rebuilds the state agrees with the one that mined it.
    let mut peer = Chain::new_fair(NetworkId::Devnet).unwrap();
    peer.try_ingest_blocks(chain.blocks.clone(), NOW + 100_000)
        .unwrap();
    assert_eq!(peer.tip_hash(), chain.tip_hash());
    assert_eq!(peer.ledger.utxo_root(), chain.ledger.utxo_root());

    let mut own_disk = Chain::new_fair(NetworkId::Devnet).unwrap();
    for b in chain.blocks.clone() {
        own_disk.apply_block_from_own_disk(b).unwrap();
    }
    assert_eq!(own_disk.ledger.utxo_root(), chain.ledger.utxo_root());
    own_disk.verify_supply().unwrap();
}

#[test]
fn a_reorg_across_the_fork_lands_on_the_right_roots() {
    let h = fork_height();
    let miner = WalletKeys::generate().address();

    // Shared history up to three blocks below the fork.
    let mut shared = Chain::new_fair(NetworkId::Devnet).unwrap();
    for i in 0..h - 3 {
        shared
            .mine_block(&miner, vec![], NOW + i * TARGET_BLOCK_TIME_SECS)
            .unwrap();
    }

    // Ours: crosses the fork by a few blocks.
    let mut ours = Chain::new_fair(NetworkId::Devnet).unwrap();
    ours.try_ingest_blocks(shared.blocks.clone(), NOW + 100_000)
        .unwrap();
    mine(&mut ours, 5, h - 3);

    // Theirs: crosses it by more, so it is heavier.
    let mut theirs = Chain::new_fair(NetworkId::Devnet).unwrap();
    theirs
        .try_ingest_blocks(shared.blocks.clone(), NOW + 100_000)
        .unwrap();
    mine(&mut theirs, 9, h - 3);
    assert!(theirs.total_work > ours.total_work);

    assert!(ours
        .maybe_reorg_to(theirs.blocks.clone(), NOW + 200_000)
        .unwrap());
    assert_eq!(ours.tip_hash(), theirs.tip_hash());
    assert_eq!(ours.ledger.utxo_root(), theirs.ledger.utxo_root());
    assert_eq!(
        ours.ledger.utxo_root(),
        theirs.blocks.last().unwrap().header.utxo_root
    );
    ours.verify_supply().unwrap();
}

#[test]
fn block_limits_drop_at_the_fork_and_always_fit_one_message() {
    let old = BlockLimits::at(false);
    let new = BlockLimits::at(true);
    assert!(new.outputs < old.outputs && new.inputs < old.inputs && new.kernels < old.kernels);

    // The largest valid block from the fork, measured the way the wire
    // spells it: every output at the payload cap.
    let who = WalletKeys::generate().address();
    let mut tx = nightfall_ledger::build_coinbase(&who, 600_000_000, 7, b"nightfall:test").unwrap();
    let mut out = tx.outputs[0].clone();
    out.payload = vec![0xff; MAX_OUTPUT_PAYLOAD_BYTES];
    let kern = tx.kernels[0].clone();
    tx.outputs = vec![out; new.outputs];
    tx.kernels = vec![kern; new.kernels];
    let input_bytes = 1_200; // generous for one input in JSON
    let bytes = serde_json::to_vec(&tx).unwrap().len() + new.inputs * input_bytes;
    assert!(
        bytes < nightfall_types::MAX_MESSAGE_BYTES,
        "largest block is {bytes} bytes"
    );
}

#[test]
fn an_oversized_payload_is_refused_only_from_the_fork() {
    let who = WalletKeys::generate().address();
    let tx = nightfall_ledger::build_coinbase(&who, 600_000_000, 7, b"nightfall:test").unwrap();
    // What every wallet writes — with the longest memo — stays far below it.
    let (paid, _) = nightfall_crypto::create_output(
        &who,
        1,
        &"m".repeat(nightfall_crypto::MEMO_LEN),
        b"nightfall:test",
    )
    .unwrap();
    assert!(paid.payload.len() <= MAX_OUTPUT_PAYLOAD_BYTES / 2);
    assert!(tx.outputs[0].payload.len() <= MAX_OUTPUT_PAYLOAD_BYTES / 2);
    let mut body = nightfall_ledger::BlockBody::aggregate(&[tx]);
    body.outputs[0].payload = vec![0; MAX_OUTPUT_PAYLOAD_BYTES + 1];
    assert!(!body.exceeds_size_limits_at(false));
    assert!(body.exceeds_size_limits_at(true));
    body.outputs[0].payload = vec![0; MAX_OUTPUT_PAYLOAD_BYTES];
    assert!(!body.exceeds_size_limits_at(true));
}

#[test]
fn the_relay_fee_floor_starts_with_the_next_block_at_the_fork() {
    use nightfall_types::DARKS_PER_NIGHT;
    // Only fee and output count matter here, so a coinbase body with an
    // edited fee is enough.
    let who = WalletKeys::generate().address();
    let base = nightfall_ledger::build_coinbase(&who, 600_000_000, 7, b"nightfall:test").unwrap();
    let shaped = |outputs: usize, fee: u64| {
        let mut tx = base.clone();
        tx.outputs = vec![base.outputs[0].clone(); outputs];
        tx.kernels[0].fee_darks = fee;
        tx
    };

    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
    let mut i = 0;
    while chain.next_height().0 < fork_height() - 1 {
        mine(&mut chain, 1, i);
        i += 1;
    }
    // Next block is the last one below the fork: no floor.
    assert!(chain.relay_fee_ok(&shaped(2, 0)).is_ok());

    mine(&mut chain, 1, i);
    assert_eq!(chain.next_height().0, fork_height());
    // Next block is the fork block.
    let wallet_fee = DARKS_PER_NIGHT / 1_000;
    assert!(chain.relay_fee_ok(&shaped(2, 0)).is_err());
    assert!(chain.relay_fee_ok(&shaped(2, wallet_fee - 1)).is_err());
    assert!(chain.relay_fee_ok(&shaped(2, wallet_fee)).is_ok());
    assert!(chain.relay_fee_ok(&shaped(10, wallet_fee)).is_ok());
    assert!(chain.relay_fee_ok(&shaped(20, wallet_fee)).is_err());
    assert!(chain.relay_fee_ok(&shaped(20, 2 * wallet_fee)).is_ok());
}

#[test]
fn the_builder_uses_the_limits_of_the_block_it_builds() {
    let who = WalletKeys::generate().address();
    let mut tx = nightfall_ledger::build_coinbase(&who, 600_000_000, 7, b"nightfall:test").unwrap();
    let kern = tx.kernels[0].clone();
    tx.kernels = vec![kern; 64];
    // 10 × 64 = 640 kernels: fine before the fork, too many after it.
    let txs: Vec<_> = (0..10)
        .map(|_| {
            let mut t = tx.clone();
            let w = WalletKeys::generate().address();
            t.outputs = nightfall_ledger::build_coinbase(&w, 1, 7, b"nightfall:test")
                .unwrap()
                .outputs;
            t
        })
        .collect();
    assert_eq!(fit_for_block_at(txs.clone(), false).fit.len(), 10);
    let after = fit_for_block_at(txs, true);
    assert!(after.fit.len() < 10 && !after.deferred.is_empty());
}
