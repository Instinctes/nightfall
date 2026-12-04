//! Additional PR100 storage-write fault coverage.
//! Real Mainnet testing is deliberately opt-in.

#![cfg(any(target_os = "linux", target_os = "android"))]

use nightfall_consensus::Chain;
use nightfall_crypto::WalletKeys;
use nightfall_storage::{now_unix, ChainStore, CHECKPOINT_IMPORT_JOURNAL};
use nightfall_types::{checkpoint_at, highest_checkpoint_height, NetworkId};

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const HORIZON_STAGE: &str = "utxo-horizon.json.tmp";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let path =
            std::env::temp_dir().join(format!("nf-write-failure-{}-{stamp}", std::process::id()));

        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn file_hash(path: &Path) -> String {
    let mut file = fs::File::open(path).unwrap();
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 1024 * 1024];

    loop {
        let count = file.read(&mut buffer).unwrap();
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }

    hasher.finalize().to_hex().to_string()
}

fn fingerprint(dir: &Path) -> Vec<(String, String)> {
    let mut entries = Vec::new();

    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();

        assert!(
            entry.file_type().unwrap().is_file(),
            "Unexpected nonregular fixture entry"
        );

        entries.push((
            entry.file_name().into_string().unwrap(),
            file_hash(&entry.path()),
        ));
    }

    entries.sort();
    entries
}

fn committed(store: &ChainStore) -> Vec<String> {
    [
        store.blocks_path(),
        store.headers_path(),
        store.horizon_path(),
        store.meta_path(),
        store.dir.join("install-id"),
    ]
    .iter()
    .map(|path| file_hash(path))
    .collect()
}

fn assert_errno(error: &anyhow::Error, expected: i32) {
    assert!(
        error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .and_then(|io| io.raw_os_error())
                == Some(expected)
        }),
        "Expected OS error {expected}, got {error:#}"
    );
}

fn require_dev_full() {
    let metadata = fs::metadata("/dev/full").unwrap();

    use std::os::unix::fs::FileTypeExt;
    assert!(metadata.file_type().is_char_device());

    let mut file = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("/dev/full unavailable");

    let error = file.write_all(b"probe").unwrap_err();

    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
}

fn devnet_pruned_chain() -> Chain {
    let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

    let miner = WalletKeys::generate().address();
    let start = now_unix();

    for i in 0..12u64 {
        chain.mine_block(&miner, vec![], start + i * 15).unwrap();
    }

    chain.prune_keep(4).unwrap();

    assert!(chain.is_pruned());

    chain
}

fn compare_state(a: &Chain, b: &Chain) {
    assert_eq!(a.tip_hash(), b.tip_hash());

    assert_eq!(a.ledger.utxo_root(), b.ledger.utxo_root());

    assert_eq!(a.ledger.kernel_sum(), b.ledger.kernel_sum());

    assert_eq!(a.total_work, b.total_work);
    assert_eq!(a.block_count(), b.block_count());
    assert_eq!(a.first_height, b.first_height);

    assert_eq!(
        a.ledger.supply.total_minted_darks,
        b.ledger.supply.total_minted_darks
    );

    assert_eq!(
        a.ledger.supply.total_burned_darks,
        b.ledger.supply.total_burned_darks
    );

    a.verify_supply().unwrap();
    b.verify_supply().unwrap();
}

fn local_write_failure(use_full: bool) {
    let scratch = Scratch::new();
    let store = ChainStore::new(&scratch.0);
    let chain = devnet_pruned_chain();

    store.save(&chain).unwrap();

    assert!(store.is_own_file_trusted());

    let before = committed(&store);
    let staging = scratch.0.join(HORIZON_STAGE);

    assert!(fs::symlink_metadata(&staging).is_err());

    if use_full {
        require_dev_full();
        symlink("/dev/full", &staging).unwrap();
    } else {
        fs::create_dir(&staging).unwrap();
    }

    let error = store.save(&chain).unwrap_err();

    if use_full {
        assert_errno(&error, libc::ENOSPC);
        fs::remove_file(&staging).unwrap();
    } else {
        assert_errno(&error, libc::EISDIR);
        fs::remove_dir(&staging).unwrap();
    }

    assert_eq!(before, committed(&store));

    let loaded = store.load_or_new(NetworkId::Devnet).unwrap();

    compare_state(&loaded, &chain);

    assert_eq!(before, committed(&store));

    assert!(store.is_own_file_trusted());

    store.save(&loaded).unwrap();

    let restarted = store.load_or_new(NetworkId::Devnet).unwrap();

    compare_state(&restarted, &chain);

    println!("PR100_LOCAL_WRITE_FAILURE_PASS");
}

#[test]
fn pr100_pruned_save_rejects_staging_directory() {
    local_write_failure(false);
}

#[test]
#[ignore = "requires accessible /dev/full"]
fn pr100_pruned_save_rejects_enospc() {
    local_write_failure(true);
}

#[test]
#[ignore = "requires complete offline Mainnet archive"]
fn pr100_real_import_enospc_refuses_restart() {
    require_dev_full();

    let archive = PathBuf::from(
        std::env::var_os("NF_PR100_ARCHIVE_COPY").expect("disposable offline archive required"),
    );

    let source_file = archive.join("blocks.bin");

    assert!(source_file.is_file());

    let source_hash = file_hash(&source_file);

    let scratch = Scratch::new();

    let snapshot = scratch.0.join("checkpoint.bin");

    let exported = ChainStore::new(&archive)
        .export_checkpoint_snapshot(&snapshot, NetworkId::Mainnet)
        .unwrap();

    let height = highest_checkpoint_height();

    assert_eq!(exported.checkpoint_height, height);

    drop(exported);

    let snapshot_hash = file_hash(&snapshot);

    let broken_dir = scratch.0.join("interrupted");

    fs::create_dir(&broken_dir).unwrap();

    let broken = ChainStore::new(&broken_dir);

    let fault = broken_dir.join(HORIZON_STAGE);

    symlink("/dev/full", &fault).unwrap();

    let error = broken
        .import_checkpoint_snapshot(&snapshot, NetworkId::Mainnet)
        .map(|_| ())
        .expect_err("ENOSPC must refuse import");

    assert_errno(&error, libc::ENOSPC);

    let journal = broken_dir.join(CHECKPOINT_IMPORT_JOURNAL);

    assert!(journal.is_file());

    assert!(!broken.meta_path().exists());

    assert!(!broken.checkpoint_scan_archive_path().exists());

    fs::remove_file(&fault).unwrap();

    let before = fingerprint(&broken_dir);

    let error = broken
        .load_or_new(NetworkId::Mainnet)
        .map(|_| ())
        .expect_err("Partial state must refuse restart");

    assert!(error.to_string().contains("interrupted checkpoint import"));

    let error = broken
        .verified_checkpoint_wallet_outputs(NetworkId::Mainnet)
        .map(|_| ())
        .expect_err("Partial state must refuse wallet scan");

    assert!(error.to_string().contains("interrupted checkpoint import"));

    let error = broken
        .import_checkpoint_snapshot(&snapshot, NetworkId::Mainnet)
        .map(|_| ())
        .expect_err("Partial state must refuse re-import");

    assert!(error.to_string().contains("interrupted checkpoint import"));

    assert_eq!(before, fingerprint(&broken_dir));

    let clean = ChainStore::new(scratch.0.join("clean"));

    let restored = clean
        .import_checkpoint_snapshot(&snapshot, NetworkId::Mainnet)
        .unwrap();

    assert_eq!(restored.tip_hash().to_hex(), checkpoint_at(height).unwrap());

    restored.verify_supply().unwrap();

    let restarted = clean.load_or_new(NetworkId::Mainnet).unwrap();

    compare_state(&restarted, &restored);

    assert!(!clean.dir.join(CHECKPOINT_IMPORT_JOURNAL).exists());

    assert!(clean.is_own_file_trusted());

    assert_eq!(source_hash, file_hash(&source_file));

    assert_eq!(snapshot_hash, file_hash(&snapshot));

    println!("PR100_REAL_ENOSPC_RECOVERY_PASS");
}
