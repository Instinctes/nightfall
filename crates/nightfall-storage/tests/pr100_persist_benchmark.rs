//! Opt-in persistence benchmark for the PR100 review.
//! Use the same verified public archive on both revisions.

use nightfall_consensus::Chain;
use nightfall_storage::{codec, now_unix, ChainStore};
use nightfall_types::NetworkId;
use std::fs::{self, File};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires a verified disposable Mainnet archive"]
fn pruned_mainnet_persist_benchmark() {
    let source = PathBuf::from(
        std::env::var_os("NF_PR100_ARCHIVE_COPY").expect("verified archive directory required"),
    );

    let mut blocks = codec::read_blocks(
        File::open(source.join("blocks.bin")).unwrap(),
        codec::Format::Binary,
    )
    .unwrap();

    assert!(blocks.len() >= 500_000);

    let tail = blocks.split_off(blocks.len() - 12);

    let mut chain = Chain::new_fair(NetworkId::Mainnet).unwrap();

    chain
        .replay_foreign_blocks(blocks, now_unix(), 2, |_| {})
        .unwrap();

    chain.prune_keep(500).unwrap();
    chain.verify_supply().unwrap();

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    let dir = std::env::temp_dir().join(format!("nf-persist-{}-{stamp}", std::process::id()));

    fs::create_dir(&dir).unwrap();

    let _scratch = Scratch(dir.clone());
    let store = ChainStore::new(&dir);

    store.save(&chain).unwrap();

    let mut samples = Vec::new();

    for block in tail {
        chain.apply_block(block, now_unix()).unwrap();
        chain.prune_keep(500).unwrap();

        let start = Instant::now();

        store.save(&chain).unwrap();

        let ms = start.elapsed().as_secs_f64() * 1000.0;

        println!("PERSIST_SAMPLE height={} ms={:.3}", chain.block_count(), ms);

        samples.push(ms);
    }

    let restarted = store.load_or_new(NetworkId::Mainnet).unwrap();

    assert_eq!(restarted.tip_hash(), chain.tip_hash());
    assert_eq!(restarted.total_work, chain.total_work);
    assert_eq!(restarted.block_count(), chain.block_count());

    assert_eq!(restarted.ledger.utxo_root(), chain.ledger.utxo_root());

    assert_eq!(restarted.ledger.kernel_sum(), chain.ledger.kernel_sum());

    restarted.verify_supply().unwrap();

    samples.sort_by(f64::total_cmp);

    let mean = samples.iter().sum::<f64>() / samples.len() as f64;

    let median = (samples[5] + samples[6]) / 2.0;

    println!(
        "PERSIST_RESULT samples={} headers={} utxos={} mean_ms={:.3} median_ms={:.3} max_ms={:.3}",
        samples.len(),
        chain.headers.len(),
        chain.horizon.as_ref().unwrap().utxos.entries.len(),
        mean,
        median,
        samples[samples.len() - 1]
    );
}
