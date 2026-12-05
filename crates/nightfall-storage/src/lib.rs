//! Chain persistence.
//!
//! Blocks are stored append-only as newline-delimited JSON. Normal operation
//! appends exactly the new blocks; only a reorg rewrites the file.
//!
//! v4 serialized the **entire chain** as pretty-printed JSON every ten seconds
//! and again after every accepted block. At 84 blocks that was already a 1.5 MB
//! rewrite; the cost grows linearly with height forever (audit finding N-05).

use nightfall_consensus::{Chain, CompactHeader};
use nightfall_crypto::{hash_multi, Commitment};
use nightfall_ledger::{state_fingerprint, LedgerState, UtxoEntry, UtxoSet};
use nightfall_types::{Hash256, Height, NetworkId};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Hash precisely the bytes consumed while deserializing an untrusted
/// checkpoint. The later durable scan archive must match these same bytes;
/// comparing only the file length cannot detect a same-size replacement.
struct CheckpointDigestReader<R: Read> {
    reader: R,
    hasher: blake3::Hasher,
    bytes: u64,
}

impl<R: Read> CheckpointDigestReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            hasher: blake3::Hasher::new(),
            bytes: 0,
        }
    }
}

impl<R: Read> Read for CheckpointDigestReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.reader.read(buf)?;
        self.hasher.update(&buf[..len]);
        self.bytes += len as u64;
        Ok(len)
    }
}

pub mod checkpoint;
const CHECKPOINT_SCAN_ARCHIVE: &str = "checkpoint-wallet-v3.bin";
const LEGACY_CHECKPOINT_SCAN_ARCHIVE: &str = "checkpoint-wallet-v2.json";
pub mod codec;
pub mod dirlock;
pub use codec::Format;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ChainMeta {
    network: NetworkId,
    genesis_hash: String,
    block_count: u64,
    protocol_version: u32,
    /// Which installation produced the validation record below.
    ///
    /// Without this, the record says only "somebody verified a file of this
    /// size", and anyone shipping `blocks.bin` next to a `chain-meta.json`
    /// turns off proof-of-work checking on every machine that unpacks it.
    /// Measured before this field existed: copying both files into a fresh
    /// datadir loaded the chain in silence, while copying `blocks.bin` alone
    /// logged "re-verifying proof of work for the whole chain".
    ///
    /// The id is random, created once per datadir, and never leaves it. A
    /// record carrying somebody else's id is not ours and buys nothing.
    #[serde(default)]
    validated_by: String,
    /// Tip hash this node validated in full, and the size of the blocks file at
    /// that moment. Both must match on reload before we trust our own past
    /// work and skip re-verifying proof of work.
    #[serde(default)]
    validated_tip: String,
    #[serde(default)]
    validated_bytes: u64,
    /// Height of the first body still in `blocks.jsonl`. Zero = archive.
    #[serde(default)]
    first_height: u64,
    #[serde(default)]
    pruned: bool,
    /// Cumulative work of the horizon prefix, decimal string.
    #[serde(default)]
    horizon_work: String,
    #[serde(default)]
    validated_horizon_bytes: u64,
    #[serde(default)]
    validated_headers_bytes: u64,

    /// Non-consensus seals: old unverified pruned datadirs fail closed.
    #[serde(default)]
    validated_horizon_fingerprint: String,
    #[serde(default)]
    validated_headers_fingerprint: String,
}

/// Sidecar written next to an exported `blocks.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub v: u32,
    pub network: NetworkId,
    pub genesis: String,
    pub tip: String,
    pub blocks: u64,
    /// `"json"` or `"binary"`. Absent in snapshots written before the binary
    /// format existed, and those are all JSON — hence the default.
    #[serde(default = "json_format_name")]
    pub format: String,
}

fn json_format_name() -> String {
    "json".to_string()
}

fn compact_headers_fingerprint(headers: &[CompactHeader]) -> Hash256 {
    let leaves: Vec<Hash256> = headers
        .iter()
        .map(|h| {
            hash_multi(
                b"nightfall:local-compact-header:v1",
                &[
                    &h.height.to_le_bytes(),
                    &h.hash.0,
                    &h.prev_hash.0,
                    &h.timestamp_unix.to_le_bytes(),
                    &h.difficulty.to_le_bytes(),
                ],
            )
        })
        .collect();

    let count = (leaves.len() as u64).to_le_bytes();
    let mut refs: Vec<&[u8]> = Vec::with_capacity(leaves.len() + 1);
    refs.push(&count);
    refs.extend(leaves.iter().map(|h| h.0.as_slice()));

    hash_multi(b"nightfall:local-compact-headers:v1", &refs)
}

pub struct ChainStore {
    pub dir: PathBuf,
}

impl ChainStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The chain file this datadir actually has.
    ///
    /// Binary when `blocks.bin` exists, JSON when only `blocks.jsonl` does,
    /// and binary for a datadir with neither — a fresh install. A node reads
    /// whichever it finds, so nothing changes for anyone who has not run
    /// `nightfalld migrate-storage`.
    pub fn blocks_path(&self) -> PathBuf {
        self.dir.join(self.format().file_name())
    }

    /// Storage encoding in use here. See `codec`.
    pub fn format(&self) -> Format {
        codec::detect(&self.dir)
    }

    /// Only the missing-seal upgrade case may offer Core's destructive
    /// recovery action. Foreign networks and interrupted recovery journals
    /// must never be auto-upgraded. This detection is read-only.
    pub fn legacy_pruned_recovery_required(&self, network: NetworkId) -> bool {
        let Some(meta) = self.read_meta() else {
            return false;
        };
        let Ok(fresh) = Chain::new_fair(network) else {
            return false;
        };
        meta.network == network
            && meta.genesis_hash == fresh.genesis_hash.to_hex()
            && meta.pruned
            && meta.first_height > 0
            && self.blocks_path().is_file()
            && self.headers_path().is_file()
            && self.horizon_path().is_file()
            && (meta.validated_horizon_fingerprint.is_empty()
                || meta.validated_headers_fingerprint.is_empty())
            && self.refuse_if_interrupted_recovery().is_ok()
    }

    /// A checkpoint import knows the cryptographic kernel sum, NOT the
    /// historical kernel/transaction counts. The scan archive is retained
    /// across restarts as a durable provenance marker for unknown counts.
    pub fn checkpoint_counts_unknown(&self) -> bool {
        fs::symlink_metadata(self.dir.join(CHECKPOINT_SCAN_ARCHIVE)).is_ok()
            || fs::symlink_metadata(self.dir.join(LEGACY_CHECKPOINT_SCAN_ARCHIVE)).is_ok()
    }

    pub fn checkpoint_scan_archive_path(&self) -> PathBuf {
        self.dir.join(CHECKPOINT_SCAN_ARCHIVE)
    }

    pub fn headers_path(&self) -> PathBuf {
        self.dir.join("headers.jsonl")
    }

    pub fn horizon_path(&self) -> PathBuf {
        self.dir.join("utxo-horizon.json")
    }

    pub fn meta_path(&self) -> PathBuf {
        self.dir.join("chain-meta.json")
    }

    /// Legacy v4 file. Its presence means the datadir holds a chain from the
    /// broken protocol.
    pub fn legacy_path(&self) -> PathBuf {
        self.dir.join("chain.json")
    }

    pub fn ensure_dir(&self) -> anyhow::Result<()> {
        fs::create_dir_all(&self.dir)?;
        Ok(())
    }

    fn stored_block_count(&self) -> u64 {
        fs::read_to_string(self.meta_path())
            .ok()
            .and_then(|s| serde_json::from_str::<ChainMeta>(&s).ok())
            .map(|m| m.block_count)
            .unwrap_or(0)
    }

    /// A random identifier for this datadir, made once and kept.
    ///
    /// Not a secret and not an identity on the network — it never leaves the
    /// machine and is only ever compared with itself. Its whole job is to let
    /// `is_own_file_trusted` tell "I verified this" apart from "a file says
    /// somebody did".
    ///
    /// A missing or unreadable id yields an empty string, which no record can
    /// match, so the failure mode is a re-verification rather than a wrongly
    /// trusted chain.
    pub fn install_id(&self) -> String {
        let path = self.dir.join("install-id");
        if let Ok(s) = fs::read_to_string(&path) {
            let s = s.trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
        let mut bytes = [0u8; 16];
        getrandom_bytes(&mut bytes);
        let id = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let _ = fs::create_dir_all(&self.dir);
        let _ = fs::write(&path, &id);
        id
    }

    /// Recognise an actual pre-seal 1.1.x pruned record.
    ///
    /// The original local installation identity and file
    /// lengths are its trust boundary. Deleted bodies
    /// cannot be authenticated retrospectively.
    ///
    /// This check is read-only. Publication happens only
    /// after successful replay and supply verification.
    pub fn legacy_pruned_migration_candidate(&self, network: NetworkId) -> bool {
        if self.refuse_if_interrupted_recovery().is_err() || self.checkpoint_counts_unknown() {
            return false;
        }

        let Ok(raw) = fs::read(self.meta_path()) else {
            return false;
        };

        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            return false;
        };

        let Some(object) = value.as_object() else {
            return false;
        };

        // Only genuinely old records are eligible.
        // Partial, empty or damaged newer seals are not.
        if object.contains_key("validated_horizon_fingerprint")
            || object.contains_key("validated_headers_fingerprint")
        {
            return false;
        }

        let Ok(meta) = serde_json::from_slice::<ChainMeta>(&raw) else {
            return false;
        };

        let Ok(genesis) = Chain::new_fair(network) else {
            return false;
        };

        if meta.network != network
            || meta.genesis_hash != genesis.genesis_hash.to_hex()
            || meta.protocol_version != nightfall_types::PROTOCOL_VERSION
            || !meta.pruned
            || meta.first_height == 0
            || meta.block_count <= meta.first_height
            || meta.validated_tip.is_empty()
            || meta.validated_by.is_empty()
        {
            return false;
        }

        let Ok(id) = fs::read_to_string(self.dir.join("install-id")) else {
            return false;
        };

        if id.trim().is_empty() || meta.validated_by != id.trim() {
            return false;
        }

        let files = [
            (self.blocks_path(), meta.validated_bytes),
            (self.horizon_path(), meta.validated_horizon_bytes),
            (self.headers_path(), meta.validated_headers_bytes),
        ];

        files.into_iter().all(|(path, expected)| {
            if expected == 0 {
                return false;
            }

            let Ok(info) = fs::symlink_metadata(&path) else {
                return false;
            };

            info.file_type().is_file() && info.len() == expected && File::open(path).is_ok()
        })
    }

    fn write_meta(&self, chain: &Chain) -> anyhow::Result<()> {
        let validated_bytes = fs::metadata(self.blocks_path())
            .map(|m| m.len())
            .unwrap_or(0);
        let validated_horizon_bytes = fs::metadata(self.horizon_path())
            .map(|m| m.len())
            .unwrap_or(0);
        let validated_headers_bytes = fs::metadata(self.headers_path())
            .map(|m| m.len())
            .unwrap_or(0);
        let (validated_horizon_fingerprint, validated_headers_fingerprint) = if chain.is_pruned() {
            let horizon = chain
                .horizon
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("pruned chain is missing its UTXO horizon"))?;

            (
                state_fingerprint(horizon).to_hex(),
                compact_headers_fingerprint(&chain.headers).to_hex(),
            )
        } else {
            (String::new(), String::new())
        };

        let meta = ChainMeta {
            network: chain.network,
            genesis_hash: chain.genesis_hash.to_hex(),
            block_count: chain.block_count(),
            protocol_version: nightfall_types::PROTOCOL_VERSION,
            validated_by: self.install_id(),
            validated_tip: chain.tip_hash().to_hex(),
            validated_bytes,
            first_height: chain.first_height,
            pruned: chain.is_pruned(),
            horizon_work: chain.horizon_work.to_string(),
            validated_horizon_bytes,
            validated_headers_bytes,
            validated_horizon_fingerprint,
            validated_headers_fingerprint,
        };
        let tmp = self.dir.join("chain-meta.json.tmp");
        {
            let mut file = File::create(&tmp)?;
            serde_json::to_writer_pretty(&mut file, &meta)?;
            file.flush()?;
            file.sync_all()?;
        }
        fs::rename(&tmp, self.meta_path())?;
        sync_dir(&self.dir)?;
        Ok(())
    }

    /// Last validated tip without replaying the chain. Used so RPC and the
    /// light API can answer while a long reload is still running.
    pub fn peek_meta(&self) -> Option<(u64, String, String)> {
        let raw = fs::read_to_string(self.meta_path()).ok()?;
        let m: ChainMeta = serde_json::from_str(&raw).ok()?;
        if m.validated_tip.is_empty() {
            return None;
        }
        Some((m.block_count, m.validated_tip, m.genesis_hash))
    }

    /// True when on-disk files are byte-for-byte what this node last validated.
    pub fn is_own_file_trusted(&self) -> bool {
        let Some(m) = self.read_meta() else {
            return false;
        };
        if m.validated_tip.is_empty() {
            return false;
        }
        // A record from another installation is somebody else's word, not
        // our own past work. This is the line that makes a downloadable
        // chain archive safe: ship the blocks, and the receiving node still
        // checks every one of them.
        let Ok(install_id) = fs::read_to_string(self.dir.join("install-id")) else {
            return false;
        };

        if m.validated_by.is_empty() || m.validated_by != install_id.trim() {
            return false;
        }
        if !self.blocks_path().exists() {
            return false;
        }
        let bytes = fs::metadata(self.blocks_path())
            .map(|x| x.len())
            .unwrap_or(0);
        if m.validated_bytes != bytes {
            return false;
        }
        let bodyless_pruned = m.pruned && m.first_height > 0 && m.block_count == m.first_height;
        if bytes == 0 && !bodyless_pruned {
            return false;
        }
        if !m.pruned && m.first_height == 0 {
            return true;
        }
        let hz = fs::metadata(self.horizon_path())
            .map(|x| x.len())
            .unwrap_or(0);
        let hd = fs::metadata(self.headers_path())
            .map(|x| x.len())
            .unwrap_or(0);

        if m.validated_horizon_bytes != hz || hz == 0 || m.validated_headers_bytes != hd || hd == 0
        {
            return false;
        }

        // A pruned datadir cannot safely bootstrap these seals from itself:
        // the discarded bodies no longer exist to reconstruct and verify the
        // horizon/header prefix independently. Missing or partial seals therefore
        // fail closed and require a resync.
        if m.validated_horizon_fingerprint.is_empty() || m.validated_headers_fingerprint.is_empty()
        {
            return false;
        }

        let horizon = match load_horizon_file(&self.horizon_path()) {
            Ok(h) => h,
            Err(_) => return false,
        };
        if state_fingerprint(&horizon).to_hex() != m.validated_horizon_fingerprint {
            return false;
        }

        let headers = match load_jsonl_headers(&self.headers_path()) {
            Ok(h) => h,
            Err(_) => return false,
        };

        compact_headers_fingerprint(&headers).to_hex() == m.validated_headers_fingerprint
    }

    fn read_meta(&self) -> Option<ChainMeta> {
        fs::read_to_string(self.meta_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    /// Roll back an archive append that reached durable storage but whose
    /// metadata commit did not.
    ///
    /// Truncation is permitted only when the prefix through
    /// `validated_bytes` reproduces the exact locally-authenticated chain
    /// named by the old metadata. This prevents a complete rewrite/reorg
    /// beside stale metadata from being mistaken for an append tail.
    fn recover_uncommitted_archive_tail(&self, network: NetworkId) -> anyhow::Result<()> {
        let Some(meta) = self.read_meta() else {
            return Ok(());
        };

        // Never repair a datadir that belongs to another network: the caller
        // refuses it, and a refusal must leave the files exactly as they were.
        if meta.network != network
            || Chain::new_fair(network)
                .map(|c| c.genesis_hash.to_hex() != meta.genesis_hash)
                .unwrap_or(true)
        {
            return Ok(());
        }

        if meta.pruned
            || meta.first_height != 0
            || meta.validated_bytes == 0
            || meta.validated_tip.is_empty()
            || meta.validated_by.is_empty()
            || meta.validated_by != self.install_id()
        {
            return Ok(());
        }

        let path = self.blocks_path();
        let actual = match fs::metadata(&path) {
            Ok(m) => m.len(),
            Err(_) => return Ok(()),
        };

        if actual <= meta.validated_bytes {
            return Ok(());
        }

        let prefix = File::open(&path)?.take(meta.validated_bytes);
        let blocks = match codec::read_blocks(prefix, self.format()) {
            Ok(blocks) => blocks,
            Err(_) => return Ok(()),
        };

        // A matching tip does not authenticate an earlier block body.
        // Full validation is limited to the exceptional crash-recovery path.
        let prefix_matches = if let Ok(mut verified) = Chain::new_fair(meta.network) {
            let now = now_unix();
            let valid = blocks
                .into_iter()
                .all(|block| verified.apply_block(block, now).is_ok());

            valid
                && verified.verify_supply().is_ok()
                && verified.block_count() == meta.block_count
                && verified.tip_hash().to_hex() == meta.validated_tip
                && verified.genesis_hash.to_hex() == meta.genesis_hash
        } else {
            false
        };

        if !prefix_matches {
            return Ok(());
        }

        let file = OpenOptions::new().write(true).open(&path)?;
        file.set_len(meta.validated_bytes)?;
        file.sync_all()?;

        tracing::warn!(
            discarded_bytes = actual - meta.validated_bytes,
            "discarded uncommitted archive tail left by interrupted save"
        );

        Ok(())
    }

    /// Rewrite the chain file in the binary encoding.
    ///
    /// Opt-in and reversible. The old `blocks.jsonl` is kept as
    /// `blocks.jsonl.pre-binary`; deleting `blocks.bin` puts the node back on
    /// JSON with nothing lost.
    ///
    /// Verified before anything is swapped: the binary file is written to a
    /// temporary name, read back, and every block hash compared against the
    /// source. A storage migration that trusts its own output is how a node
    /// ends up unable to start with no way back.
    ///
    /// Returns the old and new sizes in bytes.
    pub fn migrate_to_binary(&self) -> anyhow::Result<(u64, u64)> {
        self.refuse_if_interrupted_recovery()?;
        if self.format() == Format::Binary {
            anyhow::bail!("this datadir is already binary");
        }
        let src = self.dir.join(codec::BLOCKS_JSONL);
        if !src.exists() {
            anyhow::bail!("no {} in {}", codec::BLOCKS_JSONL, self.dir.display());
        }
        let before = fs::metadata(&src)?.len();

        let blocks = codec::read_blocks(File::open(&src)?, Format::Json)?;
        if blocks.is_empty() {
            anyhow::bail!("the chain file is empty — nothing to convert");
        }

        let tmp = self.dir.join("blocks.bin.tmp");
        {
            let mut w = BufWriter::new(File::create(&tmp)?);
            for b in &blocks {
                codec::write_block(&mut w, b, Format::Binary)?;
            }
            w.flush()?;
        }

        // Read the new file back and compare. Hashes, not lengths: a file that
        // is the right size and the wrong content is the failure worth
        // catching.
        let back = codec::read_blocks(File::open(&tmp)?, Format::Binary)?;
        if back.len() != blocks.len() {
            let _ = fs::remove_file(&tmp);
            anyhow::bail!(
                "converted file has {} blocks, source had {} — not swapping",
                back.len(),
                blocks.len()
            );
        }
        for (i, (a, b)) in blocks.iter().zip(&back).enumerate() {
            if a.hash() != b.hash() {
                let _ = fs::remove_file(&tmp);
                anyhow::bail!("block {i} differs after conversion — not swapping");
            }
        }

        let after = fs::metadata(&tmp)?.len();
        fs::rename(&tmp, self.dir.join(codec::BLOCKS_BIN))?;
        fs::rename(&src, self.dir.join("blocks.jsonl.pre-binary"))?;

        // The size recorded in the meta belongs to the file that no longer
        // exists. Leaving it would make `is_own_file_trusted` compare the new
        // file against the old length, fail, and force a full re-verification
        // on the next start — correct, but hours of it for no reason.
        if let Some(mut m) = self.read_meta() {
            m.validated_bytes = after;
            let tmp_meta = self.dir.join("chain-meta.json.tmp");
            fs::write(&tmp_meta, serde_json::to_vec_pretty(&m)?)?;
            fs::rename(tmp_meta, self.meta_path())?;
        }
        Ok((before, after))
    }

    /// Copy `blocks.jsonl` plus a small manifest. The importer still verifies
    /// every block — this is a faster start, not a trust shortcut.
    pub fn export_snapshot(&self, out: &Path) -> anyhow::Result<SnapshotManifest> {
        self.refuse_if_interrupted_recovery()?;
        if self
            .read_meta()
            .map(|m| m.pruned || m.first_height > 0)
            .unwrap_or(false)
        {
            anyhow::bail!(
                "this datadir is pruned — it cannot export a full snapshot. \
                 Resync from an archive node (a seed) first"
            );
        }
        let fmt = self.format();
        let src = self.blocks_path();
        if !src.exists() {
            anyhow::bail!("no {} in {}", fmt.file_name(), self.dir.display());
        }
        fs::create_dir_all(out)?;
        // Copy it out under the name that says what is actually inside. A
        // binary file called blocks.jsonl is the kind of thing that gets
        // discovered by a stranger's node refusing to start.
        fs::copy(&src, out.join(fmt.file_name()))?;
        let meta = self
            .read_meta()
            .ok_or_else(|| anyhow::anyhow!("no chain-meta.json — run the node once"))?;
        let snap = SnapshotManifest {
            v: 1,
            network: meta.network,
            genesis: meta.genesis_hash,
            tip: meta.validated_tip,
            blocks: meta.block_count,
            format: match fmt {
                Format::Json => "json".into(),
                Format::Binary => "binary".into(),
            },
        };
        fs::write(out.join("snapshot.json"), serde_json::to_vec_pretty(&snap)?)?;
        Ok(snap)
    }

    /// Install a snapshot directory and replay it with full PoW + supply
    /// checks. `validated_bytes` is forced to 0 so a copied file is never
    /// trusted as if this node had already verified it.
    pub fn import_snapshot(&self, from: &Path, network: NetworkId) -> anyhow::Result<Chain> {
        self.refuse_if_interrupted_recovery()?;
        // A snapshot may be either format, and the two are not
        // interchangeable by filename. Pick the file that is there, and
        // remember what it is.
        let (src, src_fmt) = if from.is_file() {
            let f = if from.extension().and_then(|e| e.to_str()) == Some("bin") {
                Format::Binary
            } else {
                Format::Json
            };
            (from.to_path_buf(), f)
        } else if from.join(codec::BLOCKS_BIN).exists() {
            (from.join(codec::BLOCKS_BIN), Format::Binary)
        } else {
            (from.join(codec::BLOCKS_JSONL), Format::Json)
        };
        if !src.exists() {
            anyhow::bail!(
                "no {} or {} at {}",
                codec::BLOCKS_BIN,
                codec::BLOCKS_JSONL,
                from.display()
            );
        }
        let manifest: Option<SnapshotManifest> = fs::read_to_string(from.join("snapshot.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        if let Some(m) = &manifest {
            if m.network != network {
                anyhow::bail!(
                    "snapshot is {:?} but {:?} was requested",
                    m.network,
                    network
                );
            }
        }
        self.ensure_dir()?;
        // Write the destination in the destination's own format. A plain copy
        // would put JSON in a file this datadir is about to read as bincode.
        let dst_fmt = self.format();
        if src_fmt == dst_fmt {
            fs::copy(&src, self.blocks_path())?;
        } else {
            let blocks = codec::read_blocks(File::open(&src)?, src_fmt)?;
            let mut w = BufWriter::new(File::create(self.blocks_path())?);
            for b in &blocks {
                codec::write_block(&mut w, b, dst_fmt)?;
            }
            w.flush()?;
        }
        let meta = ChainMeta {
            network,
            genesis_hash: manifest
                .as_ref()
                .map(|m| m.genesis.clone())
                .unwrap_or_default(),
            block_count: manifest.as_ref().map(|m| m.blocks).unwrap_or(0),
            protocol_version: nightfall_types::PROTOCOL_VERSION,
            validated_by: String::new(),
            validated_tip: String::new(),
            validated_bytes: 0,
            first_height: 0,
            pruned: false,
            horizon_work: String::new(),
            validated_horizon_bytes: 0,
            validated_headers_bytes: 0,
            validated_horizon_fingerprint: String::new(),
            validated_headers_fingerprint: String::new(),
        };
        fs::write(self.meta_path(), serde_json::to_vec_pretty(&meta)?)?;
        let chain = self.load_or_new(network)?;
        chain.verify_supply()?;
        if let Some(m) = &manifest {
            if !m.tip.is_empty() && chain.tip_hash().to_hex() != m.tip {
                anyhow::bail!(
                    "imported tip {} != snapshot tip {}",
                    chain.tip_hash().to_hex(),
                    m.tip
                );
            }
            if !m.genesis.is_empty() && chain.genesis_hash.to_hex() != m.genesis {
                anyhow::bail!(
                    "imported genesis {} != snapshot genesis {}",
                    chain.genesis_hash.to_hex(),
                    m.genesis
                );
            }
        }
        self.save(&chain)?;
        Ok(chain)
    }

    pub fn export_checkpoint_snapshot(
        &self,
        out: &Path,
        network: NetworkId,
    ) -> anyhow::Result<checkpoint::CheckpointSnapshot> {
        if out.exists() {
            anyhow::bail!("refusing to overwrite {}", out.display());
        }

        let chain = self.load_or_new(network)?;
        let snapshot = checkpoint::checkpoint_snapshot_from_chain(&chain)?;

        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let tmp = out.with_extension("tmp");
        let write_result = (|| -> anyhow::Result<()> {
            let mut writer = BufWriter::new(File::create(&tmp)?);
            checkpoint::write_portable_snapshot(&mut writer, &snapshot)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            drop(writer);
            fs::rename(&tmp, out)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }

        Ok(snapshot)
    }

    /// Re-verify the retained checkpoint artifact before any wallet can use it.
    /// A missing, corrupted, replaced or unpinned archive always fails closed.
    /// Must be called outside the node-state mutex (it replays all headers).
    pub fn verified_checkpoint_wallet_outputs(
        &self,
        network: NetworkId,
    ) -> anyhow::Result<(Chain, Vec<checkpoint::CheckpointWalletOutput>)> {
        self.refuse_if_interrupted_recovery()?;
        let current = self.dir.join(CHECKPOINT_SCAN_ARCHIVE);
        let legacy = self.dir.join(LEGACY_CHECKPOINT_SCAN_ARCHIVE);
        let exists = |p: &Path| -> anyhow::Result<bool> {
            match fs::symlink_metadata(p) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            }
        };
        let has_current = exists(&current)?;
        let has_legacy = exists(&legacy)?;
        anyhow::ensure!(
            !(has_current && has_legacy),
            "ambiguous current and legacy scan archives"
        );
        let path = if has_current { current } else { legacy };
        let metadata = fs::symlink_metadata(&path)?;
        anyhow::ensure!(
            metadata.file_type().is_file(),
            "checkpoint scan archive is not a regular file"
        );
        anyhow::ensure!(
            metadata.len() > 0 && metadata.len() <= 512 * 1024 * 1024,
            "checkpoint scan archive exceeds its bounded size"
        );

        let reader = BufReader::new(File::open(&path)?);
        let snapshot: checkpoint::CheckpointSnapshot = checkpoint::read_portable_snapshot(reader)?;

        let mut outputs = Vec::with_capacity(snapshot.utxos.len());

        for item in &snapshot.utxos {
            let idx = usize::try_from(item.height)?;
            let header = snapshot
                .headers
                .get(idx)
                .ok_or_else(|| anyhow::anyhow!("checkpoint scan output has no creation header"))?;

            outputs.push(checkpoint::CheckpointWalletOutput {
                height: item.height,
                timestamp_unix: header.timestamp_unix,
                output: item.output.clone(),
            });
        }

        // Authenticate the complete snapshot, not merely the output list.
        // The caller must also compare it to the live chain horizon.
        let verified = checkpoint::chain_from_checkpoint_snapshot(snapshot, network)?;

        Ok((verified, outputs))
    }

    /// Install authenticated checkpoint state into a fresh chain datadir.
    ///
    /// Acceptance is anchored to the checkpoint compiled into this binary.
    /// Blocks after that checkpoint are subsequently downloaded and validated
    /// through the ordinary consensus path.
    pub fn import_checkpoint_snapshot(
        &self,
        from: &Path,
        network: NetworkId,
    ) -> anyhow::Result<Chain> {
        const MAX_CHECKPOINT_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;

        self.refuse_if_interrupted_recovery()?;

        if !from.is_file() {
            anyhow::bail!("checkpoint snapshot is not a file: {}", from.display());
        }

        let bytes = fs::metadata(from)?.len();
        if bytes == 0 {
            anyhow::bail!("checkpoint snapshot is empty");
        }
        if bytes > MAX_CHECKPOINT_SNAPSHOT_BYTES {
            anyhow::bail!(
                "checkpoint snapshot is {} bytes; maximum accepted size is {}",
                bytes,
                MAX_CHECKPOINT_SNAPSHOT_BYTES
            );
        }

        if self.blocks_path().exists()
            || self.meta_path().exists()
            || self.horizon_path().exists()
            || self.headers_path().exists()
            || self.dir.join(CHECKPOINT_SCAN_ARCHIVE).exists()
            || self.dir.join(LEGACY_CHECKPOINT_SCAN_ARCHIVE).exists()
        {
            anyhow::bail!(
                "checkpoint state import requires fresh chain state; refusing to replace existing chain files"
            );
        }

        // Bind the validated in-memory snapshot to the EXACT source bytes.
        // The input is operator-supplied and can change before its second open.
        let mut authenticated_reader =
            CheckpointDigestReader::new(BufReader::new(File::open(from)?));
        let snapshot: checkpoint::CheckpointSnapshot =
            checkpoint::read_portable_snapshot(&mut authenticated_reader)
                .map_err(|e| anyhow::anyhow!("invalid checkpoint snapshot: {e}"))?;
        anyhow::ensure!(
            authenticated_reader.bytes == bytes,
            "checkpoint source changed length while being authenticated"
        );
        let authenticated_digest = authenticated_reader.hasher.finalize();

        let chain = checkpoint::chain_from_checkpoint_snapshot(snapshot, network)?;

        self.ensure_dir()?;
        // A durable marker must precede the first chain-file modification.
        // If power is lost in any later multi-file write, restart refuses.
        let marker = self.dir.join(CHECKPOINT_IMPORT_JOURNAL);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)?;
        file.write_all(b"checkpoint import in progress\n")?;
        file.sync_all()?;
        sync_dir(&self.dir)?;

        self.save(&chain)?;

        // Retain authenticated history under the crash journal.
        // An interrupted import cannot silently finish without it.
        let archive = self.dir.join(CHECKPOINT_SCAN_ARCHIVE);
        let temp = self.dir.join("checkpoint-wallet-v3.bin.tmp");

        {
            let mut source = File::open(from)?;
            let mut target = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;

            let copied = std::io::copy(&mut source, &mut target)?;

            anyhow::ensure!(
                copied == bytes,
                "checkpoint scan source changed length during import"
            );

            target.sync_all()?;
            // Close before reading back. On wasm32 `File` has no `Drop`, which
            // clippy reports for the browser build of the wallet.
            #[allow(clippy::drop_non_drop)]
            drop(target);

            // Refuse a same-size swap or in-place rewrite between parsing
            // and copying. Leave the interrupted-import marker in place on
            // mismatch; never publish a divergent wallet scan archive.
            let mut archived = CheckpointDigestReader::new(BufReader::new(File::open(&temp)?));
            std::io::copy(&mut archived, &mut std::io::sink())?;
            anyhow::ensure!(
                archived.bytes == authenticated_reader.bytes
                    && archived.hasher.finalize() == authenticated_digest,
                "checkpoint bytes changed after authentication; import interrupted"
            );
        }

        fs::rename(&temp, &archive)?;
        sync_dir(&self.dir)?;

        // Force all chain components to stable storage before clearing
        // the marker. Metadata from save() is written last.
        for path in [
            self.blocks_path(),
            self.headers_path(),
            self.horizon_path(),
            self.meta_path(),
            self.dir.join(CHECKPOINT_SCAN_ARCHIVE),
            self.dir.join("install-id"),
        ] {
            if path.exists() {
                File::open(&path)?.sync_all()?;
            }
        }
        sync_dir(&self.dir)?;
        if !self.is_own_file_trusted() {
            anyhow::bail!("checkpoint import did not produce a trusted local validation record");
        }

        fs::remove_file(&marker)?;
        sync_dir(&self.dir)?;

        /*
         * Exercise the exact normal restart path immediately. This proves that
         * the authenticated in-memory state can be represented safely by the
         * existing bodyless-pruned persistence format.
         */
        let loaded = self.load_or_new(network)?;

        if loaded.tip_hash() != chain.tip_hash()
            || loaded.ledger.utxo_root() != chain.ledger.utxo_root()
            || loaded.ledger.kernel_sum() != chain.ledger.kernel_sum()
            || loaded.ledger.supply.total_minted_darks != chain.ledger.supply.total_minted_darks
            || loaded.ledger.supply.total_burned_darks != chain.ledger.supply.total_burned_darks
            || loaded.total_work != chain.total_work
            || loaded.first_height != chain.first_height
        {
            anyhow::bail!("checkpoint state changed after persistence round-trip");
        }

        Ok(loaded)
    }

    /// Tip hash recorded alongside the stored blocks, if any.
    fn stored_tip(&self) -> Option<String> {
        fs::read_to_string(self.meta_path())
            .ok()
            .and_then(|s| serde_json::from_str::<ChainMeta>(&s).ok())
            .map(|m| m.validated_tip)
            .filter(|t| !t.is_empty())
    }

    /// Persist. Appends only what is new unless the chain shrank or diverged.
    pub fn save(&self, chain: &Chain) -> anyhow::Result<()> {
        self.ensure_dir()?;
        if chain.is_pruned() {
            return self.save_pruned(chain);
        }
        let on_disk = self.stored_block_count();
        let have = chain.block_count();

        if on_disk > have || !self.blocks_path().exists() {
            // Reorg that shortened the chain, or first write.
            return self.rewrite_all(chain);
        }

        // A reorg can leave the chain the same length or longer while replacing
        // history. Appending in that case splices the new fork onto the
        // abandoned one and produces a file that will not replay — the node
        // then refuses to start. This check runs *before* the equal-length fast
        // path precisely because same-height-different-history is the case a
        // length comparison cannot see.
        if on_disk > 0 {
            let ancestor_matches = chain
                .hash_at(on_disk - 1)
                .map(|h| h.to_hex())
                .zip(self.stored_tip())
                .map(|(current, stored)| current == stored)
                .unwrap_or(false);

            if !ancestor_matches {
                tracing::info!("chain diverged from stored history — rewriting block file");
                return self.rewrite_all(chain);
            }
        }

        if on_disk == have {
            self.write_meta(chain)?;
            return Ok(());
        }

        let mut file = BufWriter::new(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.blocks_path())?,
        );
        let fmt = self.format();
        for block in &chain.blocks[on_disk as usize..] {
            codec::write_block(&mut file, block, fmt)?;
        }

        // Metadata is the archive commit record. Durable block bytes must
        // therefore precede metadata publication.
        file.flush()?;
        file.get_ref().sync_all()?;
        drop(file);

        self.write_meta(chain)?;
        Ok(())
    }

    fn save_pruned(&self, chain: &Chain) -> anyhow::Result<()> {
        let meta = self.read_meta();
        let stored_first = meta.as_ref().map(|m| m.first_height).unwrap_or(0);
        let stored_count = meta.as_ref().map(|m| m.block_count).unwrap_or(0);
        let stored_tip = meta
            .as_ref()
            .map(|m| m.validated_tip.as_str())
            .unwrap_or("");
        let ancestor_ok = stored_count == 0
            || chain
                .hash_at(stored_count - 1)
                .map(|h| h.to_hex() == stored_tip)
                .unwrap_or(false);
        let horizon_moved = stored_first != chain.first_height;
        let need_rewrite_bodies = !self.blocks_path().exists()
            || horizon_moved
            || stored_count > chain.block_count()
            || !ancestor_ok;

        self.write_headers(chain)?;
        self.write_horizon(chain)?;

        if need_rewrite_bodies {
            self.rewrite_bodies(chain)?;
        } else if stored_count < chain.block_count() {
            let already = stored_count.saturating_sub(chain.first_height) as usize;
            let mut file = BufWriter::new(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.blocks_path())?,
            );
            let fmt = self.format();
            for block in chain.blocks.iter().skip(already) {
                codec::write_block(&mut file, block, fmt)?;
            }
            file.flush()?;
        }

        self.write_meta(chain)?;
        Ok(())
    }

    fn write_headers(&self, chain: &Chain) -> anyhow::Result<()> {
        let tmp = self.dir.join("headers.jsonl.tmp");
        {
            let mut file = BufWriter::new(File::create(&tmp)?);
            for h in &chain.headers {
                serde_json::to_writer(&mut file, h)?;
                file.write_all(b"\n")?;
            }
            file.flush()?;
        }
        fs::rename(tmp, self.headers_path())?;
        Ok(())
    }

    fn write_horizon(&self, chain: &Chain) -> anyhow::Result<()> {
        let Some(horizon) = chain.horizon.as_ref() else {
            anyhow::bail!("pruned chain is missing its UTXO horizon");
        };
        let tmp = self.dir.join("utxo-horizon.json.tmp");
        fs::write(&tmp, serde_json::to_vec(&horizon_to_file(horizon))?)?;
        fs::rename(tmp, self.horizon_path())?;
        Ok(())
    }

    fn rewrite_bodies(&self, chain: &Chain) -> anyhow::Result<()> {
        let fmt = self.format();
        let tmp = self.dir.join(format!("{}.tmp", fmt.file_name()));
        {
            let mut file = BufWriter::new(File::create(&tmp)?);
            for block in &chain.blocks {
                codec::write_block(&mut file, block, fmt)?;
            }
            file.flush()?;
        }
        fs::rename(tmp, self.blocks_path())?;
        Ok(())
    }

    fn rewrite_all(&self, chain: &Chain) -> anyhow::Result<()> {
        if chain.is_pruned() {
            self.write_headers(chain)?;
            self.write_horizon(chain)?;
            self.rewrite_bodies(chain)?;
            self.write_meta(chain)?;
            return Ok(());
        }
        let fmt = self.format();
        let tmp = self.dir.join(format!("{}.tmp", fmt.file_name()));
        {
            let mut file = BufWriter::new(File::create(&tmp)?);
            for block in &chain.blocks {
                codec::write_block(&mut file, block, fmt)?;
            }
            file.flush()?;
            file.get_ref().sync_all()?;
        }

        fs::rename(&tmp, self.blocks_path())?;
        sync_dir(&self.dir)?;

        // A crash before metadata publication leaves a complete replacement
        // beside stale metadata. Startup will revalidate it rather than
        // treating it as an authenticated append tail.
        self.write_meta(chain)?;
        Ok(())
    }

    /// Load a chain, replaying and revalidating every stored block.
    /// Load, reporting progress to the log every few seconds.
    ///
    /// The silent version printed one line — "re-verifying proof of work for
    /// the whole chain" — and then nothing for the length of the run, which on
    /// a full chain is a quarter of an hour. Every command-line user who saw
    /// that reasonably concluded the process had wedged, and the ones who
    /// killed it got to start again.
    ///
    /// Throttled by time rather than by block count: block rate depends on the
    /// machine, and a line every N blocks is a flood on a fast one and silence
    /// on a slow one.
    /// Refuse to operate on a datadir whose recovery was interrupted.
    ///
    /// `recover-stalled-fork` leaves [`RECOVERY_JOURNAL`] behind if it is
    /// interrupted mid-reset, so the datadir may be only half-reset. Every
    /// entry point that reads or rewrites the chain calls this, so a normal
    /// start, a storage migration or a snapshot export/import can never
    /// silently proceed over an unfinished recovery.
    pub fn refuse_if_interrupted_recovery(&self) -> anyhow::Result<()> {
        let checkpoint_marker = self.dir.join(CHECKPOINT_IMPORT_JOURNAL);
        match fs::symlink_metadata(&checkpoint_marker) {
            Ok(_) => anyhow::bail!(
                "interrupted checkpoint import in {}; do not start from partial chain files; restore a clean datadir",
                self.dir.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let journal = self.dir.join(RECOVERY_JOURNAL);
        // symlink_metadata, not exists(): a dangling symlink at the journal path
        // must be caught too (exists() follows it and reports "not found"), and
        // the entry must never be followed.
        let md = match fs::symlink_metadata(&journal) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(anyhow::anyhow!("checking {}: {e}", journal.display())),
        };
        let detail = if md.file_type().is_file() {
            fs::read_to_string(&journal)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("backup").and_then(|b| b.as_str()).map(String::from))
                .map(|b| format!("The original chain is backed up at {b}."))
                .unwrap_or_else(|| {
                    "The original chain is in the recovery-backup-* directory.".to_string()
                })
        } else if md.file_type().is_symlink() {
            format!(
                "{RECOVERY_JOURNAL} is a symlink, which is suspicious; it will not be followed."
            )
        } else {
            format!("{RECOVERY_JOURNAL} is not a regular file, which is suspicious.")
        };
        anyhow::bail!(
            "an interrupted recover-stalled-fork was found in {} ({} is present),\n\
             so the datadir may be only half-reset and cannot be trusted.\n\
             {}\n\
             Restore the backup into the datadir and delete {}, then try again.",
            self.dir.display(),
            RECOVERY_JOURNAL,
            detail,
            RECOVERY_JOURNAL,
        )
    }

    pub fn load_or_new(&self, network: NetworkId) -> anyhow::Result<Chain> {
        let started = std::time::Instant::now();
        let mut last = started;
        self.load_or_new_with_progress(network, move |done, total| {
            if last.elapsed().as_secs() < 5 {
                return;
            }
            last = std::time::Instant::now();
            let secs = started.elapsed().as_secs_f64();
            let rate = if secs > 0.0 { done as f64 / secs } else { 0.0 };
            match (total > 0, rate > 0.0) {
                (true, true) => {
                    let left = (total.saturating_sub(done)) as f64 / rate;
                    tracing::info!(
                        "verifying {done}/{total} blocks ({:.0}%) — about {:.0} min left",
                        done as f64 / total as f64 * 100.0,
                        (left / 60.0).ceil()
                    );
                }
                (true, false) => tracing::info!("verifying {done}/{total} blocks"),
                _ => tracing::info!("verifying {done} blocks"),
            }
        })
    }

    /// Same as [`load_or_new`], reporting `(applied, expected)` so a UI can
    /// count while the file is still being read.
    pub fn load_or_new_with_progress(
        &self,
        network: NetworkId,
        mut on_progress: impl FnMut(u64, u64),
    ) -> anyhow::Result<Chain> {
        self.ensure_dir()?;
        self.refuse_if_interrupted_recovery()?;

        if self.legacy_path().exists() && !self.blocks_path().exists() {
            anyhow::bail!(
                "This datadir contains a protocol v4 chain ({}).\n\
                 v4 is consensus-broken: its balance proof was a tautology, so any\n\
                 participant could mint unlimited NIGHT. The chain cannot be carried\n\
                 forward and v5 nodes will not peer with it.\n\
                 See docs/AUDIT-2026-08-12.md and docs/MIGRATION-v5.md.\n\
                 Move or delete the file to start the v5 chain.",
                self.legacy_path().display()
            );
        }

        if !self.blocks_path().exists() {
            return Ok(Chain::new_fair(network)?);
        }

        // Identity first, repair second: a datadir for another network is
        // refused before anything in it is touched.
        if let Some(m) = self.read_meta() {
            if m.network != network {
                anyhow::bail!(
                    "datadir holds a {:?} chain but {:?} was requested",
                    m.network,
                    network
                );
            }
        }

        self.recover_uncommitted_archive_tail(network)?;

        let meta: Option<ChainMeta> = fs::read_to_string(self.meta_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());

        // Trust our own past validation only if the blocks file is byte-for-byte
        // what it was when we recorded it. Any edit, truncation or corruption
        // changes the length and forces a full re-verification.
        let current_bytes = fs::metadata(self.blocks_path())
            .map(|m| m.len())
            .unwrap_or(0);
        let pruned = meta
            .as_ref()
            .map(|m| m.pruned || m.first_height > 0)
            .unwrap_or(false);
        let migrate_legacy = pruned && self.legacy_pruned_migration_candidate(network);
        let trusted = (self.is_own_file_trusted()) || migrate_legacy;

        if pruned && !trusted {
            anyhow::bail!(
                "pruned datadir failed the validation record. Stop the node and use nightfall-nodekit upgrade-pruned --datadir PATH --force. In Core, use the legacy pruned recovery confirmation when offered. Keep the wallet and the recovery backup."
            );
        }

        if !trusted && current_bytes > 0 {
            tracing::info!(
                "no matching validation record — re-verifying proof of work for the whole chain"
            );
        }

        let now = now_unix();
        let expected = meta.as_ref().map(|m| m.block_count).unwrap_or(0);
        let mut chain = Chain::new_fair(network)?;

        if pruned {
            let m = meta.as_ref().expect("pruned load has meta");

            let expected_horizon_height = m
                .first_height
                .checked_sub(1)
                .ok_or_else(|| anyhow::anyhow!("pruned datadir has first_height 0"))?;

            let horizon = load_horizon_file(&self.horizon_path())?
                .with_binding_height(network.binding_fork_height())
                .with_hardening_height(network.hardening_fork_height());
            if horizon.height.0 != expected_horizon_height {
                anyhow::bail!(
                    "UTXO horizon is at height {}, expected {} for first stored body {}",
                    horizon.height.0,
                    expected_horizon_height,
                    m.first_height
                );
            }

            let headers: Vec<CompactHeader> = load_jsonl_headers(&self.headers_path())?
                .into_iter()
                .filter(|h| h.height < m.first_height)
                .collect();

            if headers.len() as u64 != m.first_height {
                anyhow::bail!(
                    "headers.jsonl prefix is {} long, prune horizon is {}",
                    headers.len(),
                    m.first_height
                );
            }

            // Never trust cached chain work from chain-meta.json. The compact
            // headers are already authenticated by the local semantic seal, so
            // derive the prefix work from them instead.
            let horizon_work = headers.iter().try_fold(0u128, |sum, header| {
                sum.checked_add(header.work())
                    .ok_or_else(|| anyhow::anyhow!("horizon work overflow"))
            })?;

            chain.first_height = m.first_height;
            chain.horizon_work = horizon_work;
            chain.total_work = horizon_work;
            chain.ledger = horizon.clone();
            chain.horizon = Some(horizon);
            chain.headers = headers;
        }

        let stored_blocks = codec::read_blocks(File::open(self.blocks_path())?, self.format())?;

        if trusted {
            for (i, block) in stored_blocks.into_iter().enumerate() {
                chain
                    .apply_block_from_own_disk(block)
                    .map_err(|e| anyhow::anyhow!("stored block {i} failed revalidation: {e}"))?;
                if i == 0 || i % 128 == 0 {
                    on_progress(chain.block_count(), expected);
                }
            }
        } else {
            // Not our own validated file, so `meta.block_count` says nothing
            // about it: the total is what the file actually holds. Reporting
            // the stale figure is how a 459,000-block archive dropped into a
            // fresh datadir showed "1,153 / 1 blocks".
            let total = stored_blocks.len() as u64;
            on_progress(0, total);
            chain
                .replay_foreign_blocks(
                    stored_blocks,
                    now,
                    nightfall_crypto::default_threads(),
                    |c| on_progress(c.block_count(), total),
                )
                .map_err(|(i, e)| anyhow::anyhow!("stored block {i} failed revalidation: {e}"))?;
        }

        // The validation record must describe the chain we actually rebuilt.
        if trusted {
            if let Some(m) = &meta {
                if m.validated_tip != chain.tip_hash().to_hex() {
                    anyhow::bail!(
                        "validation record points at tip {} but the stored blocks produce {} — \
                         delete chain-meta.json to force a full re-verification",
                        m.validated_tip,
                        chain.tip_hash()
                    );
                }
            }
            if let Some(tip) = chain.blocks.last() {
                if chain.ledger.utxo_root() != tip.header.utxo_root {
                    anyhow::bail!("replayed UTXO root does not match the stored tip");
                }
                if chain.ledger.kernel_sum() != tip.header.kernel_sum {
                    anyhow::bail!("replayed kernel sum does not match the stored tip");
                }
            }
        }

        // Refuse to start on a chain whose supply does not add up. This is
        // always checked, trusted replay or not.
        chain
            .verify_supply()
            .map_err(|e| anyhow::anyhow!("stored chain violates the supply invariant: {e}"))?;

        if pruned && expected > 0 && chain.block_count() != expected {
            anyhow::bail!(
                "pruned chain rebuilt to {} blocks, meta says {expected}",
                chain.block_count()
            );
        }

        if migrate_legacy {
            anyhow::ensure!(
                self.legacy_pruned_migration_candidate(network),
                "legacy migration eligibility changed during replay"
            );

            let headers = load_jsonl_headers(&self.headers_path())?;

            anyhow::ensure!(
                compact_headers_fingerprint(&headers)
                    == compact_headers_fingerprint(&chain.headers),
                "legacy compact headers differ after replay"
            );

            let disk_horizon = load_horizon_file(&self.horizon_path())?
                .with_binding_height(network.binding_fork_height())
                .with_hardening_height(network.hardening_fork_height());

            let horizon = chain
                .horizon
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("legacy horizon missing after replay"))?;

            anyhow::ensure!(
                state_fingerprint(&disk_horizon) == state_fingerprint(horizon),
                "legacy horizon differs after replay"
            );

            // Never follow an unexpected staging symlink.
            anyhow::ensure!(
                matches!(
                    fs::symlink_metadata(
                        self.dir.join("chain-meta.json.tmp")
                    ),
                    Err(e) if e.kind()
                        == std::io::ErrorKind::NotFound
                ),
                "legacy migration metadata staging path already exists"
            );

            // The existing durable metadata writer publishes
            // both seals atomically. No chain files are rewritten.
            self.write_meta(&chain)?;

            tracing::info!(
                blocks = chain.block_count(),
                "Migrated local 1.1.x pruned validation record in place; historical local trust retained"
            );
        }

        Ok(chain)
    }
}

#[derive(Serialize, Deserialize)]
struct HorizonFile {
    height: u64,
    minted: u64,
    burned: u64,
    tx_count: u64,
    coinbase_maturity: u64,
    kernel_sum: String,
    kernel_count: u64,
    utxos: Vec<HorizonUtxo>,
}

#[derive(Serialize, Deserialize)]
struct HorizonUtxo {
    commit: String,
    output_pk: String,
    height: u64,
    is_coinbase: bool,
}

fn horizon_to_file(h: &LedgerState) -> HorizonFile {
    HorizonFile {
        height: h.height.0,
        minted: h.supply.total_minted_darks,
        burned: h.supply.total_burned_darks,
        tx_count: h.tx_count,
        coinbase_maturity: h.coinbase_maturity,
        kernel_sum: h.kernels.sum.to_hex(),
        kernel_count: h.kernels.count,
        utxos: h
            .utxos
            .entries
            .iter()
            .map(|(k, e)| HorizonUtxo {
                commit: Hash256(*k).to_hex(),
                output_pk: Hash256(e.output_pk).to_hex(),
                height: e.height,
                is_coinbase: e.is_coinbase,
            })
            .collect(),
    }
}

fn load_horizon_file(path: &Path) -> anyhow::Result<LedgerState> {
    let file: HorizonFile = serde_json::from_slice(&fs::read(path)?)
        .map_err(|e| anyhow::anyhow!("utxo-horizon.json is corrupt: {e}"))?;
    let mut utxos = UtxoSet::new();
    for u in file.utxos {
        let commit =
            Hash256::from_hex(&u.commit).map_err(|_| anyhow::anyhow!("bad commit in horizon"))?;
        let pk = Hash256::from_hex(&u.output_pk)
            .map_err(|_| anyhow::anyhow!("bad output_pk in horizon"))?;
        utxos.insert(
            Commitment(commit.0),
            UtxoEntry {
                output_pk: pk.0,
                height: u.height,
                is_coinbase: u.is_coinbase,
            },
        );
    }
    let sum = Hash256::from_hex(&file.kernel_sum)
        .map_err(|_| anyhow::anyhow!("bad kernel_sum in horizon"))?;
    Ok(LedgerState {
        height: Height(file.height),
        utxos,
        kernels: nightfall_ledger::KernelAccumulator {
            sum: Commitment(sum.0),
            count: file.kernel_count,
        },
        supply: nightfall_ledger::SupplyState {
            total_minted_darks: file.minted,
            total_burned_darks: file.burned,
        },
        tx_count: file.tx_count,
        coinbase_maturity: file.coinbase_maturity,
        // The file does not say which network it belongs to; the loader
        // re-applies the right height for the chain it is building.
        binding_height: nightfall_types::NetworkId::Mainnet.binding_fork_height(),
        hardening_height: nightfall_types::NetworkId::Mainnet.hardening_fork_height(),
    })
}

fn load_jsonl_headers(path: &Path) -> anyhow::Result<Vec<CompactHeader>> {
    let file = BufReader::new(File::open(path)?);
    let mut out = Vec::new();
    for (i, line) in file.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let h: CompactHeader = serde_json::from_str(&line)
            .map_err(|e| anyhow::anyhow!("header {i} is corrupt: {e}"))?;
        out.push(h);
    }
    Ok(out)
}

/// Datadir epoch. The August 2026 v7 chain used `nightfall/<network>/`.
/// This chain uses a sibling folder so an old wallet cannot mine the corpse.
pub const DATADIR_EPOCH: &str = "n8";

/// Written by `recover-stalled-fork` while it resets a datadir, and removed
/// only when the reset has completed and been verified. Its presence means a
/// recovery was interrupted and the datadir may be half-reset, so every load
/// path refuses to start until the operator restores the named backup.
pub const RECOVERY_JOURNAL: &str = ".recovery-journal.json";
/// Fail-closed marker while checkpoint files are being installed.
pub const CHECKPOINT_IMPORT_JOURNAL: &str = ".checkpoint-import-in-progress";

pub fn default_data_dir(network: NetworkId) -> PathBuf {
    let base = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("nightfall")
        .join(network.as_str())
        .join(DATADIR_EPOCH)
}

pub fn wallet_dir(datadir: &Path) -> PathBuf {
    datadir.join("wallet")
}

/// fsync a directory so a rename or a newly created file in it is durable.
///
/// This is what keeps the recovery journal and the backup from disagreeing
/// after a crash: the journal must reach disk before the originals are moved.
///
/// On Unix an open directory handle can be synced directly, and the error is
/// propagated. Windows has no user-space directory fsync: `FlushFileBuffers`
/// on a directory handle fails with `ERROR_ACCESS_DENIED` (5) or
/// `ERROR_INVALID_FUNCTION` (1), and NTFS instead orders directory-entry
/// (rename/create) metadata through its own journal. So on Windows the file
/// contents are what carry durability — each file is `sync_all`'d when written
/// (the journal included) — and this call recognises the expected
/// directory-flush-unsupported result as the no-op it is, while still surfacing
/// a genuine failure such as being unable to open the directory at all. The
/// rename-ordering guarantee is therefore weaker on Windows than on Unix; that
/// is a platform limitation, not something this function can close.
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const ERROR_INVALID_FUNCTION: i32 = 1;
        const ERROR_ACCESS_DENIED: i32 = 5;
        let handle = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)?;
        match handle.sync_all() {
            Ok(()) => Ok(()),
            // Flushing a directory handle is not supported on Windows; NTFS
            // journals the metadata itself, so this is a no-op, not a failure.
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(ERROR_ACCESS_DENIED) | Some(ERROR_INVALID_FUNCTION)
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        Ok(())
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Write a file containing secret material with owner-only permissions.
///
/// v4 wrote `core.seed` with the process umask, typically world-readable
/// (`0644`). Any other account on the machine could read the wallet seed and
/// steal every coin (audit finding W-01).
pub fn write_secret_file(path: &Path, contents: &str) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
            // A directory made for a secret is private too.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    // Created with owner-only permissions from the first byte. Writing first
    // and narrowing afterwards left a window in which another local account
    // could open the seed (NF-2026-006).
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // An existing file keeps its old mode through `open`; narrow it before
    // the secret goes in.
    harden_permissions(path)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Restrict a file to owner read/write.
pub fn harden_permissions(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o600);
        fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Random bytes without pulling a crate in for sixteen of them.
///
/// `getrandom` is already in the tree through the crypto crates, but this
/// module has no need of it otherwise, and a chain-id that is merely unique
/// per datadir does not need a cryptographic source. It does need to not
/// collide, hence time plus address plus process, mixed.
fn getrandom_bytes(out: &mut [u8]) {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut seed = DefaultHasher::new();
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut seed);
    std::process::id().hash(&mut seed);
    (out.as_ptr() as usize).hash(&mut seed);
    let mut x = seed.finish();
    for b in out.iter_mut() {
        // xorshift64*, enough to spread the bits of one hash over 16 bytes.
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *b = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_secret_file_is_private_from_its_first_byte() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("nf-secret-{}-{}", std::process::id(), now_unix()));
        let path = dir.join("wallet").join("seed");
        write_secret_file(&path, "00ff").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "00ff");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        // Rewriting an existing, too-open file narrows it before writing.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_secret_file(&path, "abcd").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "abcd");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Crash-injection analogue: an import persisted only the first chain
    /// file and its journal before the process disappeared. The remaining
    /// state is deliberately inconsistent and must not be accepted.
    #[test]
    fn interrupted_checkpoint_import_with_partial_chain_files_fails_closed() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nf-checkpoint-half-import-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let blocks = dir.join(codec::BLOCKS_BIN);
        let meta = dir.join("chain-meta.json");
        let journal = dir.join(CHECKPOINT_IMPORT_JOURNAL);
        fs::write(&blocks, b"truncated-before-metadata").unwrap();
        fs::write(&meta, b"{").unwrap();
        fs::write(&journal, b"in-progress").unwrap();

        let err = ChainStore::new(&dir)
            .load_or_new(NetworkId::Devnet)
            .unwrap_err()
            .to_string();
        assert!(err.contains("interrupted checkpoint import"), "{err}");
        assert_eq!(fs::read(&blocks).unwrap(), b"truncated-before-metadata");
        assert_eq!(fs::read(&meta).unwrap(), b"{");
        assert_eq!(fs::read(&journal).unwrap(), b"in-progress");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pr100_interrupted_checkpoint_with_retained_scan_archive_refuses_restart() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let dir = std::env::temp_dir().join(format!(
            "nf-pr100-partial-wallet-{}-{stamp}",
            std::process::id()
        ));

        fs::create_dir_all(&dir).unwrap();

        let marker = dir.join(CHECKPOINT_IMPORT_JOURNAL);
        let archive = dir.join(CHECKPOINT_SCAN_ARCHIVE);

        fs::write(&marker, b"partial import").unwrap();
        fs::write(&archive, b"truncated snapshot").unwrap();

        let store = ChainStore::new(&dir);

        let error = store
            .load_or_new(NetworkId::Devnet)
            .unwrap_err()
            .to_string();

        assert!(error.contains("interrupted checkpoint import"), "{error}");

        let error = store
            .verified_checkpoint_wallet_outputs(NetworkId::Devnet)
            .unwrap_err()
            .to_string();

        assert!(error.contains("interrupted checkpoint import"), "{error}");

        assert_eq!(fs::read(&archive).unwrap(), b"truncated snapshot");

        assert_eq!(fs::read(&marker).unwrap(), b"partial import");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pr100_invalid_checkpoint_scan_archive_fails_closed() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let dir = std::env::temp_dir().join(format!(
            "nf-pr100-invalid-wallet-{}-{stamp}",
            std::process::id()
        ));

        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let archive = dir.join(CHECKPOINT_SCAN_ARCHIVE);

        assert!(store
            .verified_checkpoint_wallet_outputs(NetworkId::Devnet)
            .is_err());

        fs::write(&archive, b"not a checkpoint JSON").unwrap();

        assert!(store
            .verified_checkpoint_wallet_outputs(NetworkId::Devnet)
            .is_err());

        fs::remove_file(&archive).unwrap();
        fs::create_dir(&archive).unwrap();

        assert!(store
            .verified_checkpoint_wallet_outputs(NetworkId::Devnet)
            .is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn interrupted_checkpoint_import_is_never_loaded() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nf-checkpoint-interrupt-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(CHECKPOINT_IMPORT_JOURNAL);
        fs::write(&marker, b"interrupted").unwrap();

        let error = ChainStore::new(&dir)
            .load_or_new(NetworkId::Devnet)
            .unwrap_err()
            .to_string();
        assert!(error.contains("interrupted checkpoint import"), "{error}");
        assert_eq!(fs::read(&marker).unwrap(), b"interrupted");
        fs::remove_dir_all(dir).unwrap();
    }

    /// An interrupted recovery marks the datadir unsafe for every entry
    /// point that reads or rewrites the chain, not only a normal start.
    #[test]
    fn an_interrupted_recovery_is_refused_everywhere() {
        use nightfall_crypto::WalletKeys;
        let dir =
            std::env::temp_dir().join(format!("nf-journal-{}-{}", std::process::id(), now_unix()));
        fs::create_dir_all(&dir).unwrap();
        // A JSON chain, so migrate_to_binary would otherwise have work to do.
        fs::write(dir.join(codec::BLOCKS_JSONL), b"").unwrap();
        let store = ChainStore::new(&dir);
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        let miner = WalletKeys::generate().address();
        chain.mine_block(&miner, vec![], now_unix() - 60).unwrap();
        store.save(&chain).unwrap();

        fs::write(dir.join(RECOVERY_JOURNAL), b"{\"backup\":\"bk\"}").unwrap();

        let load = store
            .load_or_new(NetworkId::Devnet)
            .unwrap_err()
            .to_string();
        assert!(load.contains("interrupted"), "load: {load}");
        let mig = store.migrate_to_binary().unwrap_err().to_string();
        assert!(mig.contains("interrupted"), "migrate: {mig}");
        let out = std::env::temp_dir().join(format!(
            "nf-journal-out-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let exp = store.export_snapshot(&out).unwrap_err().to_string();
        assert!(exp.contains("interrupted"), "export: {exp}");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn secret_files_are_owner_only() {
        let dir = std::env::temp_dir().join(format!("nf-test-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("secret.seed");
        write_secret_file(&p, "deadbeef").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "seed file must not be readable by others");
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_v4_datadir_is_refused() {
        let dir = std::env::temp_dir().join(format!("nf-legacy-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("chain.json"), "{}").unwrap();

        let store = ChainStore::new(&dir);
        let err = store.load_or_new(NetworkId::Devnet).unwrap_err();
        assert!(
            err.to_string().contains("v4"),
            "must refuse a v4 datadir loudly: {err}"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn snapshot_roundtrip_rechecks_supply() {
        let dir = std::env::temp_dir().join(format!("nf-snap-src-{}", now_unix()));
        let out = std::env::temp_dir().join(format!("nf-snap-out-{}", now_unix()));
        let dest = std::env::temp_dir().join(format!("nf-snap-dst-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        let store = ChainStore::new(&dir);
        let chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        store.save(&chain).unwrap();
        let snap = store.export_snapshot(&out).unwrap();
        assert_eq!(snap.blocks, chain.block_count());
        // The exported file is named after what is inside it.
        assert_eq!(snap.format, "binary");
        assert!(out.join(codec::BLOCKS_BIN).exists());
        assert!(!out.join(codec::BLOCKS_JSONL).exists());
        assert!(out.join("snapshot.json").exists());

        let imported = ChainStore::new(&dest)
            .import_snapshot(&out, NetworkId::Devnet)
            .unwrap();
        assert_eq!(imported.tip_hash(), chain.tip_hash());
        imported.verify_supply().unwrap();
        fs::remove_dir_all(&dir).ok();
        fs::remove_dir_all(&out).ok();
        fs::remove_dir_all(&dest).ok();
    }

    #[test]
    fn pruned_roundtrip_keeps_utxo_and_drops_bodies() {
        use nightfall_crypto::WalletKeys;
        let dir = std::env::temp_dir().join(format!("nf-prune-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        for i in 0..12u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }
        let full_count = chain.block_count();
        let tip = chain.tip_hash();
        let root = chain.ledger.utxo_root();
        let dropped = chain.prune_keep(4).unwrap();
        assert_eq!(dropped, 8);
        assert_eq!(chain.first_height, 8);
        assert_eq!(chain.blocks.len(), 4);
        assert_eq!(chain.block_count(), full_count);
        store.save(&chain).unwrap();
        assert!(store.horizon_path().exists());
        assert!(store.headers_path().exists());

        let loaded = store.load_or_new(NetworkId::Devnet).unwrap();
        assert_eq!(loaded.tip_hash(), tip);
        assert_eq!(loaded.block_count(), full_count);
        assert_eq!(loaded.first_height, 8);
        assert_eq!(loaded.blocks.len(), 4);
        assert_eq!(loaded.ledger.utxo_root(), root);
        loaded.verify_supply().unwrap();
        assert!(loaded.block_by_height(0).is_none());
        assert!(loaded.block_by_height(8).is_some());
        fs::remove_dir_all(&dir).ok();
    }

    /// The whole point of the conversion: a node that ran on JSON and a node
    /// that converted must hold the same chain. Tip, height, and UTXO root —
    /// if any of the three moved, the format changed meaning, and the format
    /// is not allowed to mean anything.
    #[test]
    fn migration_keeps_the_identical_chain() {
        use nightfall_crypto::WalletKeys;
        let dir = std::env::temp_dir().join(format!("nf-mig-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        // A fresh datadir now defaults to binary, so lay down the historic
        // file first: this test is about converting an old node.
        fs::write(dir.join(codec::BLOCKS_JSONL), b"").unwrap();
        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        for i in 0..8u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }
        store.save(&chain).unwrap();
        assert_eq!(store.format(), Format::Json, "fresh datadir starts as json");

        let (before, after) = store.migrate_to_binary().unwrap();
        assert!(after < before, "{after} B is not smaller than {before} B");
        assert_eq!(store.format(), Format::Binary);
        assert!(
            dir.join("blocks.jsonl.pre-binary").exists(),
            "the old file must survive so the operator can go back"
        );
        assert!(!dir.join(codec::BLOCKS_JSONL).exists());

        let loaded = store.load_or_new(NetworkId::Devnet).unwrap();
        assert_eq!(loaded.tip_hash(), chain.tip_hash());
        assert_eq!(loaded.block_count(), chain.block_count());
        assert_eq!(loaded.ledger.utxo_root(), chain.ledger.utxo_root());
        loaded.verify_supply().unwrap();
        fs::remove_dir_all(&dir).ok();
    }

    /// After converting, the node keeps mining into the file it now has.
    /// Appending to the abandoned .jsonl would silently split the chain in
    /// two, with the newer half in the file nothing reads.
    #[test]
    fn blocks_mined_after_migration_land_in_the_binary_file() {
        use nightfall_crypto::WalletKeys;
        let dir = std::env::temp_dir().join(format!("nf-mig-app-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        // A fresh datadir now defaults to binary, so lay down the historic
        // file first: this test is about converting an old node.
        fs::write(dir.join(codec::BLOCKS_JSONL), b"").unwrap();
        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        for i in 0..4u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }
        store.save(&chain).unwrap();
        store.migrate_to_binary().unwrap();

        let mut chain = store.load_or_new(NetworkId::Devnet).unwrap();
        for i in 4..9u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
            // save() appends only what is not on disk yet, so this exercises
            // the incremental write path, not a rewrite.
            store.save(&chain).unwrap();
        }
        let tip = chain.tip_hash();

        let reloaded = store.load_or_new(NetworkId::Devnet).unwrap();
        assert_eq!(reloaded.block_count(), chain.block_count());
        assert_eq!(reloaded.tip_hash(), tip);
        reloaded.verify_supply().unwrap();
        // The stale file must not have grown a single byte.
        let stale = fs::read_to_string(dir.join("blocks.jsonl.pre-binary")).unwrap();
        assert_eq!(
            stale.lines().count(),
            4,
            "the abandoned file was written to after the swap"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn migrating_an_already_binary_datadir_is_refused() {
        use nightfall_crypto::WalletKeys;
        let dir = std::env::temp_dir().join(format!("nf-mig-twice-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        // A fresh datadir now defaults to binary, so lay down the historic
        // file first: this test is about converting an old node.
        fs::write(dir.join(codec::BLOCKS_JSONL), b"").unwrap();
        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        chain.mine_block(&miner, vec![], now_unix()).unwrap();
        store.save(&chain).unwrap();
        store.migrate_to_binary().unwrap();

        let err = store.migrate_to_binary().unwrap_err().to_string();
        assert!(err.contains("already binary"), "got: {err}");
        fs::remove_dir_all(&dir).ok();
    }

    /// Snapshots written before the binary format exist in the wild, and a
    /// datadir created today reads bincode. Importing one into the other must
    /// convert, not copy: a straight copy puts JSON in a file the node is
    /// about to parse as bincode, and the node then refuses to start.
    #[test]
    fn a_json_snapshot_imports_into_a_binary_datadir() {
        use nightfall_crypto::WalletKeys;
        let src = std::env::temp_dir().join(format!("nf-xsnap-src-{}", now_unix()));
        let out = std::env::temp_dir().join(format!("nf-xsnap-out-{}", now_unix()));
        let dest = std::env::temp_dir().join(format!("nf-xsnap-dst-{}", now_unix()));
        fs::create_dir_all(&src).unwrap();
        // An old node: JSON on disk.
        fs::write(src.join(codec::BLOCKS_JSONL), b"").unwrap();
        let store = ChainStore::new(&src);
        assert_eq!(store.format(), Format::Json);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        for i in 0..3u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }
        store.save(&chain).unwrap();
        let snap = store.export_snapshot(&out).unwrap();
        assert_eq!(snap.format, "json");

        // A new node: binary by default.
        let dest_store = ChainStore::new(&dest);
        let imported = dest_store.import_snapshot(&out, NetworkId::Devnet).unwrap();
        assert_eq!(imported.tip_hash(), chain.tip_hash());
        assert_eq!(dest_store.format(), Format::Binary);
        imported.verify_supply().unwrap();

        // And it survives a restart, which is where a mis-copied file shows up.
        let reloaded = dest_store.load_or_new(NetworkId::Devnet).unwrap();
        assert_eq!(reloaded.tip_hash(), chain.tip_hash());

        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&out).ok();
        fs::remove_dir_all(&dest).ok();
    }

    /// The bug this test exists for: `rewrite_all` and `rewrite_bodies` wrote
    /// raw JSON regardless of the datadir's format. A reorg that shortens the
    /// chain takes that path, so a converted node would have quietly written a
    /// JSON file named blocks.bin and refused to start on the next restart.
    #[test]
    fn a_rewrite_keeps_the_format_the_datadir_is_in() {
        use nightfall_crypto::WalletKeys;
        let dir = std::env::temp_dir().join(format!("nf-rewrite-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();
        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        for i in 0..6u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }
        store.save(&chain).unwrap();
        assert_eq!(store.format(), Format::Binary);

        // Shorter chain than what is on disk: this is the reorg path, and it
        // rewrites the whole file instead of appending.
        let mut shorter = Chain::new_fair(NetworkId::Devnet).unwrap();
        for i in 0..3u64 {
            shorter
                .mine_block(&miner, vec![], now_unix() + 1000 + i * 15)
                .unwrap();
        }
        store.save(&shorter).unwrap();

        assert!(!dir.join(format!("{}.tmp", codec::BLOCKS_BIN)).exists());
        let reloaded = store.load_or_new(NetworkId::Devnet).unwrap();
        assert_eq!(reloaded.block_count(), shorter.block_count());
        assert_eq!(reloaded.tip_hash(), shorter.tip_hash());
        reloaded.verify_supply().unwrap();
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wrong_network_open_leaves_an_uncommitted_tail_untouched() {
        use nightfall_crypto::WalletKeys;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("nf-wrong-net-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        for i in 0..3u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }
        store.save(&chain).unwrap();

        // A durable but uncommitted fourth block: the interrupted-append window.
        chain.mine_block(&miner, vec![], now_unix() + 1000).unwrap();
        {
            let mut file = BufWriter::new(
                OpenOptions::new()
                    .append(true)
                    .open(store.blocks_path())
                    .unwrap(),
            );
            codec::write_block(&mut file, chain.blocks.last().unwrap(), store.format()).unwrap();
            file.flush().unwrap();
            file.get_ref().sync_all().unwrap();
        }
        let before = fs::read(store.blocks_path()).unwrap();
        let meta_before = fs::read(store.meta_path()).unwrap();

        let err = store
            .load_or_new(NetworkId::Mainnet)
            .unwrap_err()
            .to_string();
        assert!(err.contains("was requested"), "{err}");

        assert_eq!(fs::read(store.blocks_path()).unwrap(), before);
        assert_eq!(fs::read(store.meta_path()).unwrap(), meta_before);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_uncommitted_append_is_rolled_back_on_restart() {
        use nightfall_crypto::WalletKeys;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let dir =
            std::env::temp_dir().join(format!("nf-crash-append-{}-{unique}", std::process::id()));

        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

        for i in 0..3u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }

        store.save(&chain).unwrap();

        let committed_count = chain.block_count();
        let committed_tip = chain.tip_hash();
        let committed_bytes = fs::metadata(store.blocks_path()).unwrap().len();

        chain.mine_block(&miner, vec![], now_unix() + 1000).unwrap();

        // Simulate interruption after the appended block reached stable
        // storage but before chain-meta.json was committed.
        let fmt = store.format();
        {
            let mut file = BufWriter::new(
                OpenOptions::new()
                    .append(true)
                    .open(store.blocks_path())
                    .unwrap(),
            );

            codec::write_block(&mut file, chain.blocks.last().unwrap(), fmt).unwrap();
            file.flush().unwrap();
            file.get_ref().sync_all().unwrap();
        }

        assert!(fs::metadata(store.blocks_path()).unwrap().len() > committed_bytes);

        let loaded = store.load_or_new(NetworkId::Devnet).unwrap();

        assert_eq!(loaded.block_count(), committed_count);
        assert_eq!(loaded.tip_hash(), committed_tip);
        assert_eq!(
            fs::metadata(store.blocks_path()).unwrap().len(),
            committed_bytes
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn crash_recovery_preserves_corrupted_committed_prefix() {
        use nightfall_crypto::WalletKeys;

        for corrupt_body in [false, true] {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "nf-crash-corrupt-{}-{unique}-{corrupt_body}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();

            let store = ChainStore::new(&dir);
            let miner = WalletKeys::generate().address();
            let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

            for i in 0..3u64 {
                chain
                    .mine_block(&miner, vec![], now_unix() + i * 15)
                    .unwrap();
            }
            store.save(&chain).unwrap();

            let committed_len = fs::metadata(store.blocks_path()).unwrap().len();
            let mut altered = chain.blocks.clone();

            if corrupt_body {
                altered[0].body.kernels[0].reward_darks ^= 1;
                assert_eq!(altered[0].hash(), chain.blocks[0].hash());
                assert_ne!(altered[0].body.hash(), altered[0].header.body_root);
            } else {
                altered[0].header.nonce ^= 1;
                assert_ne!(altered[0].hash(), chain.blocks[0].hash());
            }

            let fmt = store.format();
            let mut bytes = Vec::new();
            for block in &altered {
                codec::write_block(&mut bytes, block, fmt).unwrap();
            }
            assert_eq!(bytes.len() as u64, committed_len);

            chain.mine_block(&miner, vec![], now_unix() + 1000).unwrap();
            codec::write_block(&mut bytes, chain.blocks.last().unwrap(), fmt).unwrap();

            let original_corrupt_len = bytes.len() as u64;
            assert!(original_corrupt_len > committed_len);
            fs::write(store.blocks_path(), &bytes).unwrap();

            store
                .recover_uncommitted_archive_tail(NetworkId::Devnet)
                .unwrap();

            assert_eq!(
                fs::metadata(store.blocks_path()).unwrap().len(),
                original_corrupt_len,
                "recovery must not truncate a corrupt committed prefix"
            );
            assert!(store.load_or_new(NetworkId::Devnet).is_err());

            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn a_pruned_chain_past_the_hardening_fork_keeps_its_seals() {
        use nightfall_crypto::WalletKeys;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("nf-prune-fork-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();
        let past = NetworkId::Devnet.hardening_fork_height() + 12;
        for i in 0..past {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }
        // The horizon itself lies past the fork.
        chain.prune_keep(4).unwrap();
        assert!(chain.first_height > NetworkId::Devnet.hardening_fork_height());

        store.save(&chain).unwrap();
        assert!(
            store.is_own_file_trusted(),
            "the seal must not depend on the leaf scheme the checker applies"
        );
        let loaded = store.load_or_new(NetworkId::Devnet).unwrap();
        assert_eq!(loaded.tip_hash(), chain.tip_hash());
        assert_eq!(loaded.ledger.utxo_root(), chain.ledger.utxo_root());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pruned_load_recomputes_horizon_work_from_authenticated_headers() {
        use nightfall_crypto::WalletKeys;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("nf-prune-work-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

        for i in 0..12u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }

        chain.prune_keep(4).unwrap();

        let expected_horizon_work = chain.horizon_work;
        let expected_total_work = chain.total_work;

        assert!(expected_horizon_work > 1);

        store.save(&chain).unwrap();
        assert!(store.is_own_file_trusted());

        // Corrupt only the cached metadata. Horizon and header seals remain
        // untouched, so the loader must not use this value for fork choice.
        let meta_path = store.meta_path();
        let mut meta: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();

        meta["horizon_work"] = serde_json::Value::String("1".to_string());
        fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();

        assert!(
            store.is_own_file_trusted(),
            "horizon_work is not itself part of the semantic file seals"
        );

        let loaded = store.load_or_new(NetworkId::Devnet).unwrap();

        assert_eq!(loaded.horizon_work, expected_horizon_work);
        assert_eq!(loaded.total_work, expected_total_work);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_pruned_validation_record_migrates_local_state_once() {
        use nightfall_crypto::WalletKeys;

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let dir = std::env::temp_dir().join(format!(
            "nf-legacy-migration-{}-{stamp}",
            std::process::id()
        ));

        fs::create_dir_all(&dir).unwrap();

        let network = NetworkId::Devnet;
        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();

        let mut chain = Chain::new_fair(network).unwrap();

        for i in 0..12u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }

        chain.prune_keep(4).unwrap();
        store.save(&chain).unwrap();

        assert!(store.is_own_file_trusted());

        let path = store.meta_path();

        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

        let object = legacy.as_object_mut().unwrap();

        object.remove("validated_horizon_fingerprint");
        object.remove("validated_headers_fingerprint");

        let original_horizon = fs::read(store.horizon_path()).unwrap();

        let original_headers = fs::read(store.headers_path()).unwrap();

        let original_blocks = fs::read(store.blocks_path()).unwrap();

        let id_path = dir.join("install-id");
        let original_id = fs::read(&id_path).unwrap();

        let invalid = [
            ("validated_by", serde_json::json!("foreign-installation")),
            ("validated_bytes", serde_json::json!(1)),
            ("validated_horizon_bytes", serde_json::json!(1)),
            ("validated_headers_bytes", serde_json::json!(1)),
            ("validated_horizon_fingerprint", serde_json::json!("")),
            ("validated_headers_fingerprint", serde_json::json!("")),
        ];

        for (key, value) in invalid {
            let mut damaged = legacy.clone();
            damaged[key] = value;

            let bytes = serde_json::to_vec_pretty(&damaged).unwrap();

            fs::write(&path, &bytes).unwrap();

            assert!(!store.legacy_pruned_migration_candidate(network), "{key}");

            assert!(store.load_or_new(network).is_err());

            assert_eq!(fs::read(&path).unwrap(), bytes);

            assert_eq!(fs::read(store.horizon_path()).unwrap(), original_horizon);

            assert_eq!(fs::read(store.headers_path()).unwrap(), original_headers);

            assert_eq!(fs::read(store.blocks_path()).unwrap(), original_blocks);
        }

        let bytes = serde_json::to_vec_pretty(&legacy).unwrap();

        fs::write(&path, &bytes).unwrap();

        // Missing identity must not be silently recreated.

        fs::remove_file(&id_path).unwrap();

        assert!(!store.legacy_pruned_migration_candidate(network));
        assert!(store.load_or_new(network).is_err());
        assert!(!id_path.exists());

        fs::write(&id_path, &original_id).unwrap();

        // Failed metadata publication must preserve old state.

        let staging = dir.join("chain-meta.json.tmp");

        fs::create_dir(&staging).unwrap();

        assert!(store.load_or_new(network).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);

        fs::remove_dir(&staging).unwrap();

        // Genuine migration must preserve the wallet and chain.

        let wallet = dir.join("wallet");
        fs::create_dir_all(&wallet).unwrap();

        fs::write(wallet.join("sentinel"), b"wallet must survive").unwrap();

        assert!(store.legacy_pruned_migration_candidate(network));

        let restored = store.load_or_new(network).unwrap();

        assert_eq!(restored.tip_hash(), chain.tip_hash());
        assert_eq!(restored.block_count(), chain.block_count());
        assert_eq!(restored.first_height, chain.first_height);
        assert_eq!(restored.total_work, chain.total_work);

        assert_eq!(restored.ledger.utxo_root(), chain.ledger.utxo_root());

        assert_eq!(restored.ledger.kernel_sum(), chain.ledger.kernel_sum());

        restored.verify_supply().unwrap();

        assert_eq!(fs::read(&id_path).unwrap(), original_id);

        assert_eq!(
            fs::read(wallet.join("sentinel")).unwrap(),
            b"wallet must survive"
        );

        assert_eq!(fs::read(store.horizon_path()).unwrap(), original_horizon);

        assert_eq!(fs::read(store.headers_path()).unwrap(), original_headers);

        assert_eq!(fs::read(store.blocks_path()).unwrap(), original_blocks);

        assert!(store.is_own_file_trusted());
        assert!(!store.legacy_pruned_migration_candidate(network));

        let sealed = fs::read(&path).unwrap();
        let restarted = store.load_or_new(network).unwrap();

        assert_eq!(restarted.tip_hash(), restored.tip_hash());
        assert_eq!(fs::read(&path).unwrap(), sealed);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pruned_validation_seal_rejects_horizon_content_change() {
        use nightfall_crypto::WalletKeys;

        let dir = std::env::temp_dir().join(format!("nf-prune-seal-hz-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

        for i in 0..12u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }

        chain.prune_keep(4).unwrap();

        let minted = chain.horizon.as_ref().unwrap().supply.total_minted_darks;
        assert!(minted >= 10, "setup needs a multi-digit minted value");

        store.save(&chain).unwrap();
        assert!(store.is_own_file_trusted());

        let path = store.horizon_path();
        let before = fs::read_to_string(&path).unwrap();

        assert!(
            before.contains("\"is_coinbase\":true"),
            "setup needs a coinbase UTXO in the horizon"
        );

        // `true` -> `false` adds one byte. Dividing a positive multi-digit
        // integer by ten removes one decimal digit, keeping the file length
        // exactly unchanged while changing semantic state.
        let smaller_minted = minted / 10;
        assert_eq!(
            minted.to_string().len(),
            smaller_minted.to_string().len() + 1
        );

        let after = before
            .replacen("\"is_coinbase\":true", "\"is_coinbase\":false", 1)
            .replacen(
                &format!("\"minted\":{minted}"),
                &format!("\"minted\":{smaller_minted}"),
                1,
            );

        assert_eq!(
            after.len(),
            before.len(),
            "setup must bypass the old length-only check"
        );

        fs::write(&path, after).unwrap();

        assert!(
            !store.is_own_file_trusted(),
            "same-length horizon mutation must invalidate the local seal"
        );

        let err = store
            .load_or_new(NetworkId::Devnet)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pruned datadir failed the validation record"),
            "got: {err}"
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pruned_validation_seal_rejects_header_content_change() {
        use nightfall_crypto::WalletKeys;

        let dir = std::env::temp_dir().join(format!("nf-prune-seal-hd-{}", now_unix()));
        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();
        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

        for i in 0..12u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }

        chain.prune_keep(4).unwrap();
        store.save(&chain).unwrap();
        assert!(store.is_own_file_trusted());

        let path = store.headers_path();
        let before = fs::read_to_string(&path).unwrap();
        let headers = load_jsonl_headers(&path).unwrap();

        let old_ts = headers[0].timestamp_unix;
        let new_ts = if old_ts % 10 == 9 {
            old_ts - 1
        } else {
            old_ts + 1
        };

        assert_eq!(old_ts.to_string().len(), new_ts.to_string().len());

        let needle = format!("\"timestamp_unix\":{old_ts}");
        let replacement = format!("\"timestamp_unix\":{new_ts}");
        assert!(before.contains(&needle));

        let after = before.replacen(&needle, &replacement, 1);

        assert_eq!(
            after.len(),
            before.len(),
            "setup must bypass the old length-only check"
        );

        fs::write(&path, after).unwrap();

        assert!(
            !store.is_own_file_trusted(),
            "same-length compact-header mutation must invalidate the local seal"
        );

        let err = store
            .load_or_new(NetworkId::Devnet)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pruned datadir failed the validation record"),
            "got: {err}"
        );

        fs::remove_dir_all(&dir).ok();
    }

    /// Missing or partial pruned integrity seals must never be regenerated
    /// from their own unverified contents, even after a failed restart.
    #[test]
    fn pruned_partial_seals_refuse_without_resealing() {
        use nightfall_crypto::WalletKeys;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let dir =
            std::env::temp_dir().join(format!("nf-partial-seal-{}-{unique}", std::process::id()));

        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();

        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

        for i in 0..12u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }

        chain.prune_keep(4).unwrap();
        store.save(&chain).unwrap();

        assert!(store.is_own_file_trusted());

        let original_meta = fs::read(store.meta_path()).unwrap();

        let original_horizon = fs::read(store.horizon_path()).unwrap();

        let original_headers = fs::read(store.headers_path()).unwrap();

        let original_blocks = fs::read(store.blocks_path()).unwrap();

        for key in [
            "validated_horizon_fingerprint",
            "validated_headers_fingerprint",
        ] {
            for missing in [true, false] {
                let mut value: serde_json::Value = serde_json::from_slice(&original_meta).unwrap();

                if missing {
                    value.as_object_mut().unwrap().remove(key);
                } else {
                    value[key] = serde_json::Value::String(String::new());
                }

                let damaged_meta = serde_json::to_vec_pretty(&value).unwrap();

                fs::write(store.meta_path(), &damaged_meta).unwrap();

                assert!(!store.is_own_file_trusted(), "{key}, missing={missing}");

                let err = store
                    .load_or_new(NetworkId::Devnet)
                    .unwrap_err()
                    .to_string();

                assert!(
                    err.contains("pruned datadir failed the validation record"),
                    "{key}, missing={missing}: {err}"
                );

                assert_eq!(fs::read(store.meta_path()).unwrap(), damaged_meta);

                assert_eq!(fs::read(store.horizon_path()).unwrap(), original_horizon);

                assert_eq!(fs::read(store.headers_path()).unwrap(), original_headers);

                assert_eq!(fs::read(store.blocks_path()).unwrap(), original_blocks);
            }
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    /// An interrupted operation must not change a valid pruned datadir;
    /// removing the deliberate test journal restores an ordinary restart.
    #[test]
    fn pruned_interrupted_restart_is_refused_and_resumable() {
        use nightfall_crypto::WalletKeys;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let dir =
            std::env::temp_dir().join(format!("nf-pruned-restart-{}-{unique}", std::process::id()));

        fs::create_dir_all(&dir).unwrap();

        let store = ChainStore::new(&dir);
        let miner = WalletKeys::generate().address();

        let mut chain = Chain::new_fair(NetworkId::Devnet).unwrap();

        for i in 0..12u64 {
            chain
                .mine_block(&miner, vec![], now_unix() + i * 15)
                .unwrap();
        }

        chain.prune_keep(4).unwrap();

        let tip = chain.tip_hash();
        let root = chain.ledger.utxo_root();

        store.save(&chain).unwrap();

        let original_meta = fs::read(store.meta_path()).unwrap();

        let original_horizon = fs::read(store.horizon_path()).unwrap();

        let original_headers = fs::read(store.headers_path()).unwrap();

        let original_blocks = fs::read(store.blocks_path()).unwrap();

        fs::write(dir.join(RECOVERY_JOURNAL), b"{\"backup\":\"crash\"}").unwrap();

        let err = store
            .load_or_new(NetworkId::Devnet)
            .unwrap_err()
            .to_string();

        assert!(err.contains("interrupted"), "{err}");

        assert_eq!(fs::read(store.meta_path()).unwrap(), original_meta);

        assert_eq!(fs::read(store.horizon_path()).unwrap(), original_horizon);

        assert_eq!(fs::read(store.headers_path()).unwrap(), original_headers);

        assert_eq!(fs::read(store.blocks_path()).unwrap(), original_blocks);

        fs::remove_file(dir.join(RECOVERY_JOURNAL)).unwrap();

        let loaded = store.load_or_new(NetworkId::Devnet).unwrap();

        assert_eq!(loaded.tip_hash(), tip);

        assert_eq!(loaded.ledger.utxo_root(), root);

        loaded.verify_supply().unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod checkpoint_byte_integrity_tests {
    use super::CheckpointDigestReader;
    use std::io::Cursor;

    #[test]
    fn checkpoint_copy_requires_exact_authenticated_bytes_not_only_length() {
        let original = br#"{"checkpoint_height":505000}"#;
        let replaced = br#"{"checkpoint_height":505001}"#;
        assert_eq!(original.len(), replaced.len());

        // Same reader used for the actual untrusted JSON parse.
        let mut verified = CheckpointDigestReader::new(Cursor::new(original));
        let _: serde_json::Value = serde_json::from_reader(&mut verified).unwrap();
        let expected_digest = verified.hasher.finalize();
        let expected_len = verified.bytes;
        assert_eq!(expected_len, original.len() as u64);

        let mut matching = CheckpointDigestReader::new(Cursor::new(original));
        std::io::copy(&mut matching, &mut std::io::sink()).unwrap();
        assert_eq!(matching.bytes, expected_len);
        assert_eq!(matching.hasher.finalize(), expected_digest);

        let mut changed = CheckpointDigestReader::new(Cursor::new(replaced));
        std::io::copy(&mut changed, &mut std::io::sink()).unwrap();
        assert_eq!(changed.bytes, expected_len);
        assert_ne!(changed.hasher.finalize(), expected_digest);
    }
}
