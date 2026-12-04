//! What the block builder offers must fit one block together — by count and
//! by wire size. Before 1.1.9 a handful of individually valid transactions
//! that were too large together made every template fail, and the fallback
//! mined empty blocks forever (NF-2026-001); and a block could pass every
//! count limit yet be too large to send (NF-2026-002).

use nightfall_consensus::{fit_for_block, BLOCK_WIRE_BUDGET_BYTES, MAX_TXS_PER_BLOCK};
use nightfall_crypto::WalletKeys;
use nightfall_ledger::{Transaction, MAX_BLOCK_KERNELS, MAX_BLOCK_OUTPUTS};
use nightfall_types::MAX_MESSAGE_BYTES;

/// A stand-in with the shape under test. `fit_for_block` only counts and
/// measures; it does not validate, so a coinbase body is enough.
fn shaped(outputs: usize, kernels: usize) -> Transaction {
    let who = WalletKeys::generate().address();
    let mut tx = nightfall_ledger::build_coinbase(&who, 600_000_000, 7, b"nightfall:test").unwrap();
    let out = tx.outputs[0].clone();
    let kern = tx.kernels[0].clone();
    tx.outputs = vec![out; outputs];
    tx.kernels = vec![kern; kernels];
    tx
}

fn json_len(tx: &Transaction) -> usize {
    serde_json::to_vec(tx).unwrap().len()
}

#[test]
fn kernel_heavy_transactions_are_split_across_blocks_not_stuck() {
    // The reported shape: 17 × 64 kernels = 1,088 > 1,024.
    let txs: Vec<Transaction> = (0..17).map(|_| shaped(1, 64)).collect();
    let fit = fit_for_block(txs);
    let kernels: usize = fit.fit.iter().map(|t| t.kernels.len()).sum();
    assert!(!fit.fit.is_empty(), "something must always be minable");
    assert!(
        kernels < MAX_BLOCK_KERNELS,
        "the coinbase needs one kernel too"
    );
    assert_eq!(fit.fit.len() + fit.deferred.len(), 17);
    assert!(!fit.deferred.is_empty());
    assert!(fit.never.is_empty(), "nothing here is too large on its own");
}

#[test]
fn output_heavy_transactions_stay_within_the_wire_budget() {
    // The reported shape: 3 × 512 outputs is within the count limit and far
    // beyond what one message carries.
    let txs: Vec<Transaction> = (0..3).map(|_| shaped(512, 1)).collect();
    let fit = fit_for_block(txs);
    let bytes: usize = fit.fit.iter().map(json_len).sum();
    let outputs: usize = fit.fit.iter().map(|t| t.outputs.len()).sum();
    assert!(!fit.fit.is_empty());
    assert!(bytes <= BLOCK_WIRE_BUDGET_BYTES, "{bytes} bytes");
    assert!(outputs < MAX_BLOCK_OUTPUTS);
    assert_eq!(fit.fit.len() + fit.deferred.len(), 3);
}

#[test]
fn a_transaction_too_large_for_any_block_is_marked_for_eviction() {
    let huge = shaped(1_400, 1);
    assert!(json_len(&huge) > BLOCK_WIRE_BUDGET_BYTES);
    let fit = fit_for_block(vec![huge, shaped(1, 1)]);
    assert_eq!(fit.never.len(), 1);
    assert_eq!(fit.fit.len(), 1, "what fits still goes in");
}

#[test]
fn the_budget_leaves_room_for_header_coinbase_and_envelope() {
    // A block travels as one message; its transactions get at most the
    // budget and everything else must fit in what is left.
    const { assert!(BLOCK_WIRE_BUDGET_BYTES + 512 * 1024 <= MAX_MESSAGE_BYTES) };
    let coinbase = shaped(1, 1);
    assert!(json_len(&coinbase) < 64 * 1024);
}

#[test]
fn the_same_output_twice_never_shares_a_block() {
    let a = shaped(1, 1);
    let b = a.clone();
    let fit = fit_for_block(vec![a, b]);
    assert_eq!(fit.fit.len(), 1);
    assert_eq!(fit.deferred.len(), 1);
}

#[test]
fn the_transaction_count_limit_is_kept() {
    let txs: Vec<Transaction> = (0..MAX_TXS_PER_BLOCK + 5).map(|_| shaped(1, 1)).collect();
    let fit = fit_for_block(txs);
    assert!(fit.fit.len() < MAX_TXS_PER_BLOCK);
}
