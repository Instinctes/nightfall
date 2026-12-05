//! Wallet state: key storage, output scanning, coin selection, spending.
//!
//! Shared by the CLI wallet and the Core GUI so the two can never drift apart.

use anyhow::{bail, Context};
use curve25519_dalek::scalar::Scalar;
use nightfall_consensus::Block;
use nightfall_crypto::{
    scan_candidate, scan_output, Address, Commitment, ScanCandidate, WalletKeys,
};
use nightfall_ledger::{build_transfer_with, Payment, Spendable, Transaction, MAX_INPUTS};
use nightfall_storage::write_secret_file;
use nightfall_types::{Amount, NetworkId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

mod coin_selection;
mod receipt;
pub use receipt::{verify_receipt, PaymentReceipt, ReceiptKind, ReceiptProof, RECEIPT_VERSION};
/// The payment request: what a payee asks for, as one checkable line.
pub mod air;
pub mod amount_input;
pub mod counter;
pub mod payment_request;
pub mod recovery;
pub mod swap_journal;
pub mod vault;
/// Per-platform filesystem primitives for the vault adapter. Private: the
/// order of operations belongs to `vault_store`, not to its callers — and it
/// follows `vault_store` off the browser, where there is no filesystem for any
/// of it to mean anything.
#[cfg(not(target_arch = "wasm32"))]
mod vault_fs;
#[cfg(not(target_arch = "wasm32"))]
pub mod vault_store;

/// An encrypted-store directory is a permanent no-downgrade marker, even if
/// provisioning was interrupted before its first snapshot. Errors fail closed.
pub fn vault_required(datadir: &Path, seed_name: &str) -> std::io::Result<bool> {
    match fs::symlink_metadata(datadir.join(format!("{seed_name}.vault"))) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// An output this wallet owns, as persisted to disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedOutput {
    pub commit: Commitment,
    pub value: u64,
    /// Blinding factor, hex-encoded scalar.
    pub blind_hex: String,
    /// One-time key offset, hex-encoded scalar.
    pub key_offset_hex: String,
    pub memo: String,
    pub height: u64,
    pub spent: bool,
    /// Coinbase outputs are subject to a maturity delay before they can be
    /// spent. The GUI shows them separately so a miner is never confused by a
    /// balance they cannot yet use.
    #[serde(default)]
    pub is_coinbase: bool,
}

impl OwnedOutput {
    fn scalar(hex_str: &str) -> anyhow::Result<Scalar> {
        let raw = hex::decode(hex_str).context("bad scalar hex")?;
        if raw.len() != 32 {
            bail!("scalar must be 32 bytes");
        }
        let mut b = [0u8; 32];
        b.copy_from_slice(&raw);
        Option::<Scalar>::from(Scalar::from_canonical_bytes(b))
            .context("non-canonical scalar in wallet file")
    }

    pub fn to_spendable(&self, keys: &WalletKeys) -> anyhow::Result<Spendable> {
        let blind = Self::scalar(&self.blind_hex)?;
        let offset = Self::scalar(&self.key_offset_hex)?;
        Ok(Spendable {
            commit: self.commit,
            value: self.value,
            blind,
            spend_secret: keys.spend_secret() + offset,
        })
    }
}

/// One output from the light-client `scan_feed`.
#[derive(Clone, Debug)]
pub struct LightOutput {
    pub height: u64,
    pub timestamp: u64,
    pub commit: String,
    pub ephemeral_pk: String,
    pub output_pk: String,
    pub view_tag: u8,
    pub payload: String,
    pub coinbase: bool,
}

impl LightOutput {
    fn as_candidate(&self) -> Option<ScanCandidate> {
        let commit = decode32(&self.commit)?;
        let ephemeral_pk = decode32(&self.ephemeral_pk)?;
        let output_pk = decode32(&self.output_pk)?;
        let payload = hex::decode(&self.payload).ok()?;
        Some(ScanCandidate {
            commit: Commitment(commit),
            ephemeral_pk,
            output_pk,
            view_tag: self.view_tag,
            payload,
        })
    }
}

fn decode32(hex_str: &str) -> Option<[u8; 32]> {
    let raw = hex::decode(hex_str).ok()?;
    (raw.len() == 32).then(|| {
        let mut a = [0u8; 32];
        a.copy_from_slice(&raw);
        a
    })
}

fn outputs_share_spent_with_us(spent: &BTreeSet<[u8; 32]>, known: &BTreeSet<[u8; 32]>) -> bool {
    spent.iter().any(|c| known.contains(c))
}

/// Which way value moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Received,
    Sent,
    /// Block subsidy earned by mining.
    Mined,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Direction::Received => "Received",
            Direction::Sent => "Sent",
            Direction::Mined => "Mined",
        }
    }
}

/// One line in the activity list.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryEntry {
    pub direction: Direction,
    pub amount: u64,
    pub fee: u64,
    pub memo: String,
    /// `None` while the transaction is still in the mempool.
    pub height: Option<u64>,
    /// Local identifier. For a send this is the pre-aggregation txid; for a
    /// receive it is the output commitment. Neither survives on chain as a
    /// transaction — aggregation is the point.
    pub txid: String,
    pub timestamp: u64,
    /// Commitments this entry spent. Used to recognise the send as confirmed
    /// once a block consumes them.
    #[serde(default)]
    pub spent_commits: Vec<[u8; 32]>,
    /// The transaction as it was broadcast, so it can be sent again.
    ///
    /// A new payment is handed to exactly one randomly chosen peer, which is
    /// what stops an observer attributing it to this node. Nothing re-sends it.
    /// Before 0.8.2 the transaction was thrown away the moment it was handed
    /// over, so a single dropped hop meant the payment simply ceased to exist
    /// while the wallet said "pending" for ever. It happened; see
    /// `docs/HISTORY.md`.
    ///
    /// `None` on entries written by older versions. Those cannot be re-sent —
    /// a rescan releases the coins instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    /// This payment came out of a restored backup and must never go back on
    /// the wire by itself.
    ///
    /// A backup is a photograph of the past. A payment that was pending when
    /// it was taken may since have confirmed, expired, or had its coins spent
    /// another way — the backup cannot know which. Re-broadcasting on the
    /// wallet's own initiative would mean acting on that stale photograph, so
    /// every imported outgoing entry is kept out of [`Wallet::resendable`].
    /// This includes currently confirmed entries: a later reorg can make them
    /// pending again, but cannot provide fresh permission to broadcast them.
    ///
    /// This does not freeze the entry: a scan that finds the payment on chain
    /// still confirms it normally. Only the automatic re-send is withheld.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quarantined: bool,
    /// Locally released after canonical-chain validation. Kept for history; never retried.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
}

/// A send waiting for the chain: what it spends and, when known, what it
/// creates.
struct PendingSend {
    txid: String,
    spends: BTreeSet<[u8; 32]>,
    creates: Option<BTreeSet<[u8; 32]>>,
}

impl PendingSend {
    fn of(entry: &HistoryEntry) -> Self {
        Self {
            txid: entry.txid.clone(),
            spends: entry.spent_commits.iter().copied().collect(),
            creates: entry.created_commits(),
        }
    }

    fn inputs_consumed(&self, spent: &BTreeSet<[u8; 32]>) -> bool {
        !self.spends.is_empty() && self.spends.iter().all(|c| spent.contains(c))
    }

    /// Whether this send's own outputs are among `seen`. A send recorded by
    /// an older version has no transaction on record and keeps the old rule.
    fn created_seen(&self, seen: &BTreeSet<[u8; 32]>) -> bool {
        match &self.creates {
            Some(created) => created.iter().any(|c| seen.contains(c)),
            None => true,
        }
    }
}

impl HistoryEntry {
    pub fn is_pending(&self) -> bool {
        self.height.is_none() && !self.failed
    }

    /// Commitments of the outputs this send created, when the signed
    /// transaction is on record. Seeing the inputs consumed is not enough to
    /// call a send confirmed — another transaction may have spent them — so
    /// the send must also have put one of these on the chain (audit R07).
    fn created_commits(&self) -> Option<BTreeSet<[u8; 32]>> {
        let raw = self.raw.as_deref()?;
        let tx: Transaction = serde_json::from_str(raw).ok()?;
        Some(tx.outputs.iter().map(|o| o.commit.0).collect())
    }

    /// Pending, imported from a backup, and therefore not acted on alone.
    pub fn needs_owner_decision(&self) -> bool {
        self.quarantined && self.is_pending()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AirSignature {
    intent: String,
    raw: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WalletFile {
    outputs: Vec<OwnedOutput>,
    /// Height already scanned, so a re-sync does not restart from genesis.
    scanned_to: u64,
    #[serde(default)]
    history: Vec<HistoryEntry>,
    /// Chain height when this wallet was created, or the height its owner
    /// named when restoring from a phrase.
    ///
    /// A wallet cannot own an output that predates its keys, so scanning below
    /// this height is guaranteed to find nothing. That guarantee is what makes
    /// a mobile wallet feasible at all: there is no index from an address to
    /// its outputs — deliberately — so discovering a payment costs one scalar
    /// multiplication per output on chain. Starting at the tip makes a fresh
    /// wallet's initial scan free; starting at zero makes it grow without
    /// bound.
    ///
    /// Defaults to 0, which is the only safe value for wallets written before
    /// this field existed: they may well hold coins from genesis.
    #[serde(default)]
    birth_height: u64,
    /// Commitments held by an in-progress swap. Must not be selected for a
    /// normal payment — otherwise the lock is spent out from under the swap.
    #[serde(default)]
    reserved: Vec<String>,
    /// Hash of the block at `scanned_to`, as the chain looked when it was read.
    ///
    /// `scanned_to` alone is a height, and a height does not identify a chain.
    /// After a reorg the node's block at that height is a different block, and
    /// an incremental scan resuming there walks a history this wallet never
    /// saw: outputs from the discarded branch stay as spendable balance no node
    /// will accept, and a payment that was undone still reads "confirmed".
    /// `reconcile_with` already repairs all of that, but only on a rescan from
    /// genesis, where absence really means absence. Nothing detected that a
    /// rescan was needed.
    ///
    /// This is the missing half: one hash, compared against the first block of
    /// the next page, which is by construction the block at `scanned_to`.
    ///
    /// Empty means unknown — every wallet written before this field existed,
    /// and a fresh one before its first scan. Historical state without an
    /// anchor requires canonical reconciliation, never blind adoption of the
    /// current block hash. A fresh birth-height-only wallet may start normally.
    #[serde(default)]
    scanned_tip: String,
    /// The till's open and settled invoices. See [`crate::counter`].
    ///
    /// They live inside the wallet's encrypted snapshot rather than beside it,
    /// because a shop's references, amounts and descriptions are its business
    /// and a plaintext file of them next to an encrypted vault would undo the
    /// point of the vault. Nothing here is a key, and none of it is needed to
    /// spend: a till reads it with a view key.
    ///
    /// `default` for the same reason as the fields above, and with the same
    /// consequence: a wallet file written by this version cannot be read by
    /// one that predates the field, because this struct denies unknown fields.
    #[serde(default)]
    invoices: Vec<counter::Invoice>,
    /// Durable answers for the offline signer, retained across rescans.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    air_signed: BTreeMap<String, AirSignature>,
    /// Swap handshake and executor checkpoints belong in the encrypted wallet,
    /// never in a plaintext sidecar. Omitted for wallets without swap records.
    #[serde(default, skip_serializing_if = "swap_journal::Journal::is_empty")]
    swap_journal: swap_journal::Journal,
}

/// Balance split by what the user can actually do with it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Balances {
    /// Spendable right now.
    pub available: u64,
    /// Mined but still inside the coinbase maturity window.
    pub immature: u64,
    /// Outgoing, waiting for a block.
    pub pending_out: u64,
}

impl Balances {
    pub fn total(&self) -> u64 {
        self.available.saturating_add(self.immature)
    }
}

pub struct Wallet {
    pub keys: WalletKeys,
    pub network: NetworkId,
    pub seed_path: PathBuf,
    db_path: PathBuf,
    db: WalletFile,
    /// Desktop/CLI write the output file. The web wallet keeps state in the
    /// browser and must not touch a filesystem that is not there.
    persist: bool,
}

impl Drop for Wallet {
    fn drop(&mut self) {
        self.keys.zeroize();
        for output in &mut self.db.outputs {
            output.blind_hex.zeroize();
            output.key_offset_hex.zeroize();
            output.memo.zeroize();
            output.value.zeroize();
        }
        for entry in &mut self.db.history {
            entry.memo.zeroize();
            entry.amount.zeroize();
            entry.fee.zeroize();
            if let Some(raw) = &mut entry.raw {
                raw.zeroize();
            }
        }
        for answer in self.db.air_signed.values_mut() {
            answer.intent.zeroize();
            answer.raw.zeroize();
        }
    }
}

/// True when `blocks` is a contiguous history from this wallet's beginning
/// through at least everything it has already seen.
///
/// Reconcile is destructive: anything not in the slice is treated as gone.
/// That is only safe when the slice cannot simply have omitted later blocks.
fn covers_canonical_history(
    blocks: &[Block],
    birth_height: u64,
    scanned_to: u64,
    outputs: &[OwnedOutput],
) -> bool {
    let Some(first) = blocks.first() else {
        return false;
    };
    let start = first.header.height.0;
    if start != 0 && start != birth_height {
        return false;
    }
    for (i, b) in blocks.iter().enumerate() {
        if b.header.height.0 != start + i as u64 {
            return false;
        }
    }
    let last = blocks.last().map(|b| b.header.height.0).unwrap_or(start);
    let max_out = outputs.iter().map(|o| o.height).max().unwrap_or(0);
    last >= scanned_to && last >= max_out
}

impl Wallet {
    /// Open an existing wallet or create a new one, scanning from genesis.
    pub fn open(datadir: &Path, network: NetworkId, seed_name: &str) -> anyhow::Result<Self> {
        Self::open_at(datadir, network, seed_name, None, None)
    }

    /// Create a wallet that begins life at `birth_height`.
    ///
    /// Only meaningful when the wallet is actually new — an existing wallet
    /// keeps the birth height it was created with, because lowering it would
    /// not re-scan and raising it could skip coins already received.
    pub fn create_at_height(
        datadir: &Path,
        network: NetworkId,
        seed_name: &str,
        birth_height: u64,
    ) -> anyhow::Result<Self> {
        Self::open_at(datadir, network, seed_name, None, Some(birth_height))
    }

    /// Restore a wallet from a BIP-39 recovery phrase.
    ///
    /// `birth_height` should be a height the wallet certainly did not exist
    /// before. **Guessing too high silently loses coins**: the scan skips the
    /// blocks that contain them and the balance is simply wrong, with nothing
    /// to indicate why. Guessing too low only costs time. When the owner is
    /// unsure, pass `0`.
    pub fn restore_from_phrase(
        datadir: &Path,
        network: NetworkId,
        seed_name: &str,
        phrase: &str,
        birth_height: u64,
    ) -> anyhow::Result<Self> {
        let keys = WalletKeys::from_mnemonic(phrase)?;
        Self::open_at(datadir, network, seed_name, Some(keys), Some(birth_height))
    }

    fn open_at(
        datadir: &Path,
        network: NetworkId,
        seed_name: &str,
        provided: Option<WalletKeys>,
        birth_height: Option<u64>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !vault_required(datadir, seed_name)?,
            "Encrypted wallet or interrupted vault migration found. Open the vault; plaintext fallback and replacement seeds are disabled."
        );
        create_private_dir(datadir)?;
        let seed_path = datadir.join(seed_name);
        let db_path = datadir.join(format!("{seed_name}.outputs.json"));
        let mut seed_present = match fs::symlink_metadata(&seed_path) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let db_present = match fs::symlink_metadata(&db_path) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        anyhow::ensure!(seed_present || !db_present,
            "Wallet database exists but its seed is missing. Preserve the database and recover the original seed; no replacement seed was created.");
        match fs::symlink_metadata(db_path.with_extension("json.tmp")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("Unfinished wallet database save found. Preserve both database files and resolve the interrupted save before opening the wallet."),
        }

        if let Some(keys) = provided {
            if seed_present {
                bail!(
                    "{} already exists — refusing to overwrite a seed. \
                     Move it aside first if you really mean to replace it.",
                    seed_path.display()
                );
            }
            write_secret_file(&seed_path, &hex::encode(keys.seed))?;
            seed_present = true;
        }

        let keys = if seed_present {
            let hex_seed = fs::read_to_string(&seed_path)?;
            let bytes = hex::decode(hex_seed.trim()).context("seed file is not hex")?;
            if bytes.len() != 32 {
                bail!("seed must be 32 bytes of hex");
            }
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&bytes);
            // Repair permissions on wallets created by older builds.
            let _ = nightfall_storage::harden_permissions(&seed_path);
            WalletKeys::from_seed(seed)
        } else {
            let keys = WalletKeys::generate();
            write_secret_file(&seed_path, &hex::encode(keys.seed))?;
            keys
        };

        let existed = db_present;
        let mut db: WalletFile = if existed {
            serde_json::from_str(&fs::read_to_string(&db_path)?)
                .context("wallet database is damaged or unsupported; original file preserved")?
        } else {
            WalletFile::default()
        };
        db.swap_journal.validate()?;
        anyhow::ensure!(db.swap_journal.is_empty(),
            "Swap recovery data found in plaintext wallet storage. Preserve the file; use the encrypted recovery workflow.");

        // A birth height applies to a wallet being created, not to one being
        // reopened. Changing it later would either skip blocks that were never
        // scanned or claim to have scanned blocks that were not.
        if !existed {
            if let Some(h) = birth_height {
                db.birth_height = h;
                db.scanned_to = h;
            }
        }

        let wallet = Self {
            keys,
            network,
            seed_path,
            db_path,
            db,
            persist: true,
        };
        if !existed {
            wallet.save()?;
        }
        Ok(wallet)
    }

    pub fn address(&self) -> Address {
        self.keys.address()
    }

    /// The string users share to receive funds.
    pub fn address_string(&self) -> String {
        self.address().encode()
    }

    /// Watch-only credential. Reveals all incoming and outgoing amounts and
    /// memos, but cannot spend.
    pub fn view_key_string(&self) -> String {
        self.keys.view_key().encode()
    }

    pub fn balance(&self) -> Amount {
        let pending = self.pending_input_commits();
        Amount(
            self.db
                .outputs
                .iter()
                .filter(|o| !o.spent)
                .filter(|o| !pending.contains(&o.commit.0))
                .map(|o| o.value)
                .sum(),
        )
    }

    pub fn spendable_count(&self) -> usize {
        let pending = self.pending_input_commits();
        self.db
            .outputs
            .iter()
            .filter(|o| !o.spent && !pending.contains(&o.commit.0))
            .count()
    }

    pub fn outputs(&self) -> &[OwnedOutput] {
        &self.db.outputs
    }

    pub fn scanned_to(&self) -> u64 {
        self.db.scanned_to
    }

    /// Publish an isolated scan candidate without changing identity or storage.
    /// The host must check that no edit occurred since it copied the candidate.
    pub fn adopt_scan_state(&mut self, mut candidate: Wallet) -> anyhow::Result<()> {
        anyhow::ensure!(
            !candidate.persist
                && candidate.network == self.network
                && candidate.keys.seed == self.keys.seed
                && candidate.address() == self.address(),
            "Scan candidate belongs to a different wallet."
        );
        let previous = std::mem::replace(&mut self.db, std::mem::take(&mut candidate.db));
        if let Err(error) = self.save() {
            self.db = previous;
            return Err(error);
        }
        Ok(())
    }

    /// The block hash supplied by the last anchored scan. A light client trusts
    /// its node for this hash; storing it detects changes, not invalid proof of work.
    pub fn scan_anchor(&self) -> &str {
        &self.db.scanned_tip
    }

    /// A deliberate light rescan retains outgoing records but clears chain
    /// observations. That exact state can establish its first anchor at birth.
    pub fn needs_light_rebuild(&self) -> bool {
        self.db.scanned_tip.is_empty()
            && self.has_scanned_history()
            && !(self.db.scanned_to == self.db.birth_height
                && self.db.outputs.is_empty()
                && self.db.reserved.is_empty()
                && self.db.history.iter().all(|entry| {
                    entry.direction == Direction::Sent && entry.is_pending() && entry.quarantined
                }))
    }

    /// Distinguish observations from a fresh wallet's requested birth height.
    /// An old empty scan can also have missed payments on a replacement chain.
    pub fn has_scanned_history(&self) -> bool {
        self.db.scanned_to > self.db.birth_height
            || !self.db.scanned_tip.is_empty()
            || !self.db.outputs.is_empty()
            || !self.db.history.is_empty()
            || !self.db.reserved.is_empty()
    }

    /// Whether this wallet's observations are tied to a known chain.
    ///
    /// False for every wallet written before the anchor existed. Such a wallet
    /// is not broken and not untrusted — it simply cannot prove which chain it
    /// was reading, so an incremental page is refused until one complete
    /// canonical pass has established provenance. The caller that owns a chain
    /// (`WalletState::sync_from_node`) uses this to decide what to ask for; the
    /// answer must never be used to *skip* the check.
    pub fn needs_canonical_pass(&self) -> bool {
        self.db.scanned_tip.is_empty() && self.has_scanned_history()
    }

    /// Read-only canonical-anchor preflight for native scanning and sending.
    /// Unknown historical provenance is not established by adopting today's
    /// block hash: old wallets need a complete canonical reconciliation first.
    pub fn check_scan_anchor(&self, block: &Block) -> anyhow::Result<()> {
        anyhow::ensure!(
            block.header.height.0 == self.db.scanned_to,
            "The node did not provide the wallet's scan anchor at height {}.",
            self.db.scanned_to
        );
        if self.db.scanned_tip.is_empty() {
            anyhow::ensure!(!self.has_scanned_history(),
                "Wallet scan history has no canonical block anchor. Preserve a backup and rebuild the scan before sending.");
            return Ok(());
        }
        let seen = block.hash().to_hex();
        anyhow::ensure!(seen == self.db.scanned_tip,
            "the chain changed below the scan position: block {} is now {}, this wallet last saw {}. Preserve a backup and reconcile the wallet before sending.",
            self.db.scanned_to, Self::short(&seen), Self::short(&self.db.scanned_tip));
        Ok(())
    }

    /// Height below which this wallet cannot own anything.
    pub fn birth_height(&self) -> u64 {
        self.db.birth_height
    }

    /// The height a sync should start requesting blocks from.
    ///
    /// Never below the birth height even if `scanned_to` somehow is — a
    /// truncated or hand-edited wallet file should cost time, not correctness.
    pub fn scan_from(&self) -> u64 {
        self.db.scanned_to.max(self.db.birth_height)
    }

    /// This wallet's seed as a BIP-39 recovery phrase. Secret — anyone holding
    /// these words holds the funds.
    pub fn recovery_phrase(&self) -> String {
        self.keys.to_mnemonic()
    }

    fn save(&self) -> anyhow::Result<()> {
        if self.persist {
            let datadir = self
                .seed_path
                .parent()
                .context("wallet folder unavailable")?;
            let seed_name = self
                .seed_path
                .file_name()
                .and_then(|s| s.to_str())
                .context("invalid wallet seed filename")?;
            anyhow::ensure!(
                !vault_required(datadir, seed_name)?,
                "Vault migration has started; writing legacy plaintext is disabled."
            );
        }
        if !self.persist {
            return Ok(());
        }
        let tmp = self.db_path.with_extension("json.tmp");
        // Private from the first byte: the file holds blinding factors, and
        // `fs::write` created it with whatever the umask allowed until the
        // rename (audit R09).
        write_private_file(&tmp, &serde_json::to_vec_pretty(&self.db)?)?;
        fs::rename(&tmp, &self.db_path)?;
        // The output file contains blinding factors — treat it as secret.
        let _ = nightfall_storage::harden_permissions(&self.db_path);
        Ok(())
    }

    /// Wallet that never writes disk. Used by the browser build.
    pub fn in_memory(network: NetworkId, keys: WalletKeys, birth_height: u64) -> Self {
        Self {
            keys,
            network,
            seed_path: PathBuf::new(),
            db_path: PathBuf::new(),
            db: WalletFile {
                birth_height,
                scanned_to: birth_height,
                ..WalletFile::default()
            },
            persist: false,
        }
    }

    /// Seed + scan database as JSON, for the browser to store.
    pub fn export_state(&self) -> anyhow::Result<String> {
        #[derive(Serialize)]
        struct Export<'a> {
            v: u32,
            network: &'a str,
            seed: &'a str,
            db: &'a WalletFile,
        }
        let mut seed_hex = Zeroizing::new([0u8; 64]);
        hex::encode_to_slice(self.keys.seed, &mut seed_hex[..])?;
        Ok(serde_json::to_string(&Export {
            v: 1,
            network: self.network.as_str(),
            seed: std::str::from_utf8(&seed_hex[..])?,
            db: &self.db,
        })?)
    }

    /// Restore a wallet from state handed in from outside this process — a
    /// browser vault, an import — which is bounded by
    /// [`vault::MAX_PLAINTEXT_BYTES`] before it is parsed.
    pub fn import_state(blob: &str) -> anyhow::Result<Self> {
        if blob.len() > vault::MAX_PLAINTEXT_BYTES {
            bail!("wallet state is too large");
        }
        Self::import_own_state(blob)
    }

    /// Restore a working copy from this process's own [`Wallet::export_state`].
    ///
    /// Core clones the open wallet this way for every background scan. That
    /// state is not outside input, and its size grows with every output the
    /// wallet owns: a miner passes the external-import bound after some tens
    /// of thousands of blocks, and the scan then stopped for good
    /// ("wallet state is too large", issue #64). Not for untrusted input —
    /// use [`Wallet::import_state`] for that.
    pub fn import_own_state(blob: &str) -> anyhow::Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Import<'a> {
            v: u32,
            network: &'a str,
            seed: &'a str,
            db: WalletFile,
        }
        let state: Import<'_> = serde_json::from_str(blob).context("invalid wallet state")?;
        state.db.swap_journal.validate()?;
        if state.v != 1 {
            bail!("unsupported wallet state version");
        }
        let network = match state.network {
            "mainnet" => NetworkId::Mainnet,
            "testnet" => NetworkId::Testnet,
            "devnet" => NetworkId::Devnet,
            _ => bail!("unknown wallet network"),
        };
        let mut seed = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(state.seed, &mut seed[..]).context("seed must be 32 bytes of hex")?;
        let keys = WalletKeys::from_seed(*seed);
        Ok(Self {
            keys,
            network,
            seed_path: PathBuf::new(),
            db_path: PathBuf::new(),
            db: state.db,
            persist: false,
        })
    }

    /// Ingest a contiguous page whose boundary hashes were checked against one
    /// trusted node. Call on a candidate and persist it before publishing it.
    /// The range includes the previous scan height, so its first hash must
    /// still equal our saved anchor. This is continuity, not consensus validation.
    pub fn ingest_anchored_scan_page(
        &mut self,
        outputs: &[LightOutput],
        spent_hex: &[String],
        from: u64,
        scanned_to: u64,
        from_hash: &str,
        scanned_hash: &str,
    ) -> anyhow::Result<u32> {
        anyhow::ensure!(
            !self.persist,
            "Anchored light scans require an in-memory candidate."
        );
        let first_hash = decode32(from_hash).context("Invalid scan start hash.")?;
        let last_hash = decode32(scanned_hash).context("Invalid scan end hash.")?;
        anyhow::ensure!(
            from == self.scan_from() && scanned_to >= from,
            "Scan page does not continue the saved wallet position."
        );
        anyhow::ensure!(scanned_to - from < 1024, "Scan page exceeds 1024 blocks.");
        anyhow::ensure!(
            from != scanned_to || first_hash == last_hash,
            "A single-block scan page must have the same start and end hash."
        );
        anyhow::ensure!(!self.needs_light_rebuild(),
            "Saved scan history has no block anchor. Preserve a backup and explicitly rebuild the scan before sending.");
        if self.db.scanned_tip.is_empty() {
            anyhow::ensure!(
                from == self.db.birth_height,
                "An initial anchored scan must begin at the wallet birth height."
            );
        } else {
            anyhow::ensure!(decode32(&self.db.scanned_tip) == Some(first_hash),
                "The chain changed below the scan position. Preserve a backup and rebuild the scan before sending.");
        }
        let mut seen = BTreeSet::new();
        for output in outputs {
            anyhow::ensure!(
                (from..=scanned_to).contains(&output.height),
                "Scan output lies outside the requested block range."
            );
            let candidate = output
                .as_candidate()
                .context("Malformed scan output encoding.")?;
            anyhow::ensure!(
                seen.insert(candidate.commit.0),
                "Duplicate scan output commitment."
            );
            // No length check on the payload: this wallet writes 120 bytes,
            // but any output on the chain is in the page, and from the 2.0
            // upgrade a valid one may carry up to 256 (before it, any). One
            // foreign output of another length refused the whole page and
            // stopped every browser scan behind it (audit R04). An output
            // that is not ours simply does not decrypt.
            for point in [
                candidate.commit.0,
                candidate.ephemeral_pk,
                candidate.output_pk,
            ] {
                anyhow::ensure!(
                    curve25519_dalek::ristretto::CompressedRistretto(point)
                        .decompress()
                        .is_some(),
                    "Invalid scan output curve point."
                );
            }
        }
        anyhow::ensure!(
            spent_hex.iter().all(|value| decode32(value).is_some()),
            "Malformed spent-output commitment."
        );
        // Every fallible page preflight precedes mutation. The enclosing Vault
        // candidate provides rollback if encryption or persistence later fails.
        let found = self.ingest_scan_page(outputs, spent_hex, scanned_to)?;
        self.db.scanned_tip = hex::encode(last_hash);
        self.save()?;
        Ok(found)
    }

    /// Rebuild chain discoveries without erasing local invoices or signed sends.
    /// Every old send is withheld and pending until the new scan observes its
    /// inputs. An absent transaction is never permission to spend those inputs.
    pub fn begin_light_rescan(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.persist,
            "Light rescans require an in-memory candidate."
        );
        anyhow::ensure!(
            !self.has_swap_recovery() && !self.has_reservations(),
            "Resolve swap recovery records and reservations before rebuilding the scan."
        );
        self.db.outputs.clear();
        self.db
            .history
            .retain(|entry| entry.direction == Direction::Sent);
        for entry in &mut self.db.history {
            entry.height = None;
            entry.quarantined = true;
        }
        self.db.scanned_to = self.db.birth_height;
        self.db.scanned_tip.clear();
        self.save()
    }

    /// Ingest one light-client `scan_feed` page. Used by phones.
    pub fn ingest_scan_page(
        &mut self,
        outputs: &[LightOutput],
        spent_hex: &[String],
        scanned_to: u64,
    ) -> anyhow::Result<u32> {
        let view = self.keys.view_key();
        let known: BTreeSet<[u8; 32]> = self.db.outputs.iter().map(|o| o.commit.0).collect();
        let mut found = 0u32;
        let mut spent_commits: BTreeSet<[u8; 32]> = BTreeSet::new();
        for h in spent_hex {
            if let Ok(raw) = hex::decode(h) {
                if raw.len() == 32 {
                    let mut c = [0u8; 32];
                    c.copy_from_slice(&raw);
                    spent_commits.insert(c);
                }
            }
        }
        let mut new_history: Vec<HistoryEntry> = Vec::new();
        let pending: Vec<PendingSend> = self
            .db
            .history
            .iter()
            .filter(|e| e.is_pending() && e.direction == Direction::Sent)
            .map(PendingSend::of)
            .collect();
        let mut confirmed: Vec<(String, u64, u64)> = Vec::new();
        let mut conflicted: Vec<String> = Vec::new();
        let page_outputs: BTreeSet<[u8; 32]> = outputs
            .iter()
            .filter_map(|o| o.as_candidate().map(|c| c.commit.0))
            .collect();

        for out in outputs {
            let Some(cand) = out.as_candidate() else {
                continue;
            };
            if known.contains(&cand.commit.0) {
                continue;
            }
            if let Some(d) = scan_candidate(&view, &cand) {
                self.db.outputs.push(OwnedOutput {
                    commit: d.commit,
                    value: d.value,
                    blind_hex: hex::encode(d.blind.to_bytes()),
                    key_offset_hex: hex::encode(d.key_offset.to_bytes()),
                    memo: d.memo.clone(),
                    height: out.height,
                    spent: false,
                    is_coinbase: out.coinbase,
                });
                if out.coinbase || !outputs_share_spent_with_us(&spent_commits, &known) {
                    new_history.push(HistoryEntry {
                        direction: if out.coinbase {
                            Direction::Mined
                        } else {
                            Direction::Received
                        },
                        amount: d.value,
                        fee: 0,
                        memo: d.memo,
                        height: Some(out.height),
                        txid: hex::encode(d.commit.0),
                        timestamp: out.timestamp,
                        spent_commits: Vec::new(),
                        raw: None,
                        // Found on chain by this wallet, not read out of a
                        // backup, and incoming besides: nothing to withhold.
                        quarantined: false,
                        failed: false,
                    });
                }
                found += 1;
            }
        }

        for send in &pending {
            if send.inputs_consumed(&spent_commits) {
                if send.created_seen(&page_outputs) {
                    let h = outputs.iter().map(|o| o.height).max().unwrap_or(scanned_to);
                    let ts = outputs.iter().map(|o| o.timestamp).max().unwrap_or(0);
                    confirmed.push((send.txid.clone(), h, ts));
                } else {
                    conflicted.push(send.txid.clone());
                }
            }
        }
        self.mark_conflicted(&conflicted);

        for o in self.db.outputs.iter_mut() {
            if spent_commits.contains(&o.commit.0) {
                o.spent = true;
            }
        }
        for (txid, height, ts) in confirmed {
            if let Some(e) = self
                .db
                .history
                .iter_mut()
                .find(|e| e.txid == txid && e.height.is_none())
            {
                e.height = Some(height);
                e.timestamp = ts;
            }
        }
        for e in new_history {
            if !self
                .db
                .history
                .iter()
                .any(|x| x.txid == e.txid && x.direction == e.direction)
            {
                self.db.history.push(e);
            }
        }
        self.db.history.sort_by(|a, b| {
            b.height
                .unwrap_or(u64::MAX)
                .cmp(&a.height.unwrap_or(u64::MAX))
        });
        if scanned_to > self.db.scanned_to {
            self.db.scanned_to = scanned_to;
        }
        self.save()?;
        Ok(found)
    }

    /// Establish a fresh restored wallet from independently verified
    /// checkpoint UTXOs. Never use untrusted external API data here.
    /// Existing histories must use full archive reconciliation.
    pub fn ingest_authenticated_checkpoint_outputs(
        &mut self,
        outputs: &[LightOutput],
        checkpoint_height: u64,
        checkpoint_hash: &str,
    ) -> anyhow::Result<u32> {
        anyhow::ensure!(
            !self.has_scanned_history()
                && self.db.scanned_tip.is_empty()
                && self.db.scanned_to == self.db.birth_height,
            "checkpoint recovery requires a fresh, unscanned wallet"
        );

        anyhow::ensure!(
            checkpoint_height >= self.db.birth_height,
            "checkpoint precedes wallet birth height"
        );

        let anchor = decode32(checkpoint_hash).context("invalid authenticated checkpoint hash")?;

        let mut seen = BTreeSet::new();

        for output in outputs {
            anyhow::ensure!(
                output.height >= self.db.birth_height && output.height <= checkpoint_height,
                "checkpoint output outside wallet history"
            );
            anyhow::ensure!(
                seen.insert(output.commit.as_str()),
                "duplicate checkpoint output"
            );
        }

        self.db.scanned_tip = hex::encode(anchor);

        let result = self.ingest_scan_page(outputs, &[], checkpoint_height);

        if result.is_err() {
            self.db.scanned_tip.clear();
        }

        result
    }

    /// The first post-checkpoint body has no retained overlap block.
    /// Authenticate its parent against the saved checkpoint anchor.
    pub fn scan_blocks_after_checkpoint(&mut self, blocks: &[Block]) -> anyhow::Result<u32> {
        let first = blocks
            .first()
            .context("empty checkpoint continuation page")?;

        anyhow::ensure!(
            self.scan_from().checked_add(1) == Some(first.header.height.0)
                && !self.db.scanned_tip.is_empty()
                && first.header.prev_hash.to_hex() == self.db.scanned_tip,
            "post-checkpoint body does not extend the wallet's saved chain"
        );

        for pair in blocks.windows(2) {
            anyhow::ensure!(
                pair[0].header.height.0.checked_add(1) == Some(pair[1].header.height.0)
                    && pair[1].header.prev_hash == pair[0].hash(),
                "post-checkpoint scan page is not continuous"
            );
        }

        self.scan_blocks_inner(blocks, false)
    }

    /// Scan blocks for outputs belonging to this wallet and mark spent ones.
    ///
    /// Returns how many new outputs were discovered.
    pub fn scan_blocks(&mut self, blocks: &[Block]) -> anyhow::Result<u32> {
        self.check_chain_continuity(blocks)?;
        self.scan_blocks_inner(blocks, false)
    }

    /// Adopt a node chain that now ends *below* this wallet's scan position.
    ///
    /// This is what a chain resync off a dead branch looks like from here: the
    /// node threw away a branch the wallet had already scanned past, and the
    /// network's chain is shorter than the abandoned one. The ordinary checks
    /// are right to refuse that as an incremental page — the wallet would be
    /// asked to scan a height it has "already" seen — and before 1.0.6 the
    /// result was a wallet that waited for ever for the node to catch up with
    /// a branch nobody else was on.
    ///
    /// `blocks` must be the node's whole chain from the birth height (or from
    /// genesis). That is the one range in which absence means absence, so the
    /// usual reconcile runs over it: outputs the chain no longer contains go,
    /// spent flags are recomputed, and sends confirmed only on the abandoned
    /// branch return to pending and are withheld from automatic re-sending.
    /// Nothing is broadcast.
    pub fn rebase_on_shorter_chain(&mut self, blocks: &[Block]) -> anyhow::Result<u32> {
        let first = blocks
            .first()
            .ok_or_else(|| anyhow::anyhow!("The node supplied no blocks to rebase on."))?;
        let start = first.header.height.0;
        anyhow::ensure!(
            start == 0 || start == self.db.birth_height,
            "A rebase needs the chain from the wallet's birth height ({}), not from {start}.",
            self.db.birth_height
        );
        for (i, b) in blocks.iter().enumerate() {
            anyhow::ensure!(
                b.header.height.0 == start + i as u64,
                "The node's chain has a gap at height {}. Nothing was changed.",
                start + i as u64
            );
        }
        let last = blocks.last().map(|b| b.header.height.0).unwrap_or(start);
        anyhow::ensure!(
            last < self.db.scanned_to,
            "The node's chain reaches {last}, which is not below the wallet's scan at {}. Use an ordinary scan.",
            self.db.scanned_to
        );
        self.scan_blocks_inner(blocks, true)
    }

    /// Preserve impossible sends as failed and release only surviving inputs.
    /// The caller must hold the canonical node state lock through persistence.
    /// Inputs still claimed by another pending send remain reserved.
    pub fn release_sends(
        &mut self,
        txids: &[String],
        unspend: &BTreeSet<[u8; 32]>,
    ) -> anyhow::Result<usize> {
        let before_history = self.db.history.clone();
        let before_outputs = self.db.outputs.clone();
        let mut removed = 0;
        for entry in &mut self.db.history {
            if entry.direction == Direction::Sent
                && entry.is_pending()
                && txids.contains(&entry.txid)
            {
                entry.failed = true;
                entry.quarantined = true;
                removed += 1;
            }
        }
        if removed == 0 {
            return Ok(0);
        }
        let still_claimed = self.pending_input_commits();
        for o in self.db.outputs.iter_mut() {
            if unspend.contains(&o.commit.0) && !still_claimed.contains(&o.commit.0) {
                o.spent = false;
            }
        }
        if let Err(error) = self.save() {
            self.db.history = before_history;
            self.db.outputs = before_outputs;
            return Err(error);
        }
        Ok(removed)
    }

    fn scan_blocks_inner(
        &mut self,
        blocks: &[Block],
        force_canonical: bool,
    ) -> anyhow::Result<u32> {
        let view = self.keys.view_key();
        let known: BTreeSet<[u8; 32]> = self.db.outputs.iter().map(|o| o.commit.0).collect();
        let mut found = 0u32;
        let mut spent_commits: BTreeSet<[u8; 32]> = BTreeSet::new();
        // A forced canonical pass replaces the scan position outright: the old
        // one belongs to a branch the node has abandoned.
        let mut highest = if force_canonical {
            blocks.first().map(|b| b.header.height.0).unwrap_or(0)
        } else {
            self.scan_from()
        };
        let mut new_history: Vec<HistoryEntry> = Vec::new();
        let mut confirmed: Vec<(String, u64, u64)> = Vec::new();

        // Commitments this wallet has spent but not yet seen confirmed, mapped
        // to the pending history entry that is waiting for them. Aggregation
        // removes transaction identity from the chain, so a send is confirmed
        // by observing its *inputs* consumed — not by finding a txid.
        let pending: Vec<PendingSend> = self
            .db
            .history
            .iter()
            .filter(|e| e.is_pending() && e.direction == Direction::Sent)
            .map(PendingSend::of)
            .collect();
        let mut conflicted: Vec<String> = Vec::new();

        for block in blocks {
            highest = highest.max(block.header.height.0);
            let body = &block.body;

            for input in &body.inputs {
                spent_commits.insert(input.commit.0);
            }

            // Which of our pending sends did this block settle?
            let block_outputs: BTreeSet<[u8; 32]> =
                body.outputs.iter().map(|o| o.commit.0).collect();
            for send in &pending {
                if send.inputs_consumed(&spent_commits)
                    && !confirmed.iter().any(|(t, _, _)| *t == send.txid)
                    && !conflicted.contains(&send.txid)
                {
                    if send.created_seen(&block_outputs) {
                        confirmed.push((
                            send.txid.clone(),
                            block.header.height.0,
                            block.header.timestamp_unix,
                        ));
                    } else {
                        conflicted.push(send.txid.clone());
                    }
                }
            }

            // An output we own is *change* if this block also consumed
            // something of ours. Without transaction boundaries that is the
            // best the wallet can determine — and it is enough, because the
            // send is already in the history.
            let block_spent_ours = body.inputs.iter().any(|i| known.contains(&i.commit.0));

            for out in &body.outputs {
                if known.contains(&out.commit.0) {
                    continue;
                }
                if let Some(d) = scan_output(&view, out) {
                    let is_coinbase = out.features.is_coinbase();

                    self.db.outputs.push(OwnedOutput {
                        commit: d.commit,
                        value: d.value,
                        blind_hex: hex::encode(d.blind.to_bytes()),
                        key_offset_hex: hex::encode(d.key_offset.to_bytes()),
                        memo: d.memo.clone(),
                        height: block.header.height.0,
                        spent: false,
                        is_coinbase,
                    });

                    if is_coinbase || !block_spent_ours {
                        new_history.push(HistoryEntry {
                            direction: if is_coinbase {
                                Direction::Mined
                            } else {
                                Direction::Received
                            },
                            amount: d.value,
                            fee: 0,
                            memo: d.memo,
                            height: Some(block.header.height.0),
                            txid: hex::encode(d.commit.0),
                            timestamp: block.header.timestamp_unix,
                            spent_commits: Vec::new(),
                            raw: None,
                            // Found on chain by this wallet, not read out of a
                            // backup, and incoming besides: nothing to withhold.
                            quarantined: false,
                            failed: false,
                        });
                    }
                    found += 1;
                }
            }
        }

        for o in self.db.outputs.iter_mut() {
            if spent_commits.contains(&o.commit.0) {
                o.spent = true;
            }
        }

        // Everything above only ever adds. That is correct while the chain only
        // grows, and wrong the moment it does not.
        //
        // A reorg replaces blocks that were canonical a second ago. Outputs
        // received in them no longer exist; inputs spent in them are unspent
        // again; sends that were confirmed are back to unconfirmed. None of
        // that was noticed here — a coin received in a discarded block stayed
        // in the wallet as spendable balance that no node would accept, and a
        // payment that was undone still read "confirmed in block N".
        //
        // Absence only means absence when the slice is the whole history this
        // wallet can own. A single 128-block page that happens to start at
        // height 0 is not that — treating it as one dropped every later
        // output, and a sync that stopped after the first page lost them
        // for good.
        if force_canonical
            || covers_canonical_history(
                blocks,
                self.db.birth_height,
                self.db.scanned_to,
                &self.db.outputs,
            )
        {
            self.reconcile_with(blocks, &spent_commits);
        }

        self.mark_conflicted(&conflicted);

        // Promote pending sends to confirmed.
        for (txid, height, ts) in confirmed {
            if let Some(e) = self
                .db
                .history
                .iter_mut()
                .find(|e| e.txid == txid && e.height.is_none())
            {
                e.height = Some(height);
                e.timestamp = ts;
            }
        }

        // Append discoveries, skipping anything already recorded.
        for e in new_history {
            if !self
                .db
                .history
                .iter()
                .any(|x| x.txid == e.txid && x.direction == e.direction && x.amount == e.amount)
            {
                self.db.history.push(e);
            }
        }
        self.db.history.sort_by(|a, b| {
            b.height
                .unwrap_or(u64::MAX)
                .cmp(&a.height.unwrap_or(u64::MAX))
        });

        self.db.scanned_to = highest;
        // Remember which chain that height was on. Written from the block the
        // page actually ended at, not from the node's current tip — those are
        // the same thing only while nothing is moving, and this field exists
        // precisely for when something is.
        if let Some(anchor) = blocks.iter().find(|b| b.header.height.0 == highest) {
            self.db.scanned_tip = anchor.hash().to_hex();
        }
        self.save()?;
        Ok(found)
    }

    /// First twelve characters of a hash, for a message a person will read.
    ///
    /// Not for comparison — the check itself uses the whole hash. A truncated
    /// hash in an error is a courtesy; a truncated hash in a condition is a
    /// collision waiting to be someone's missing balance.
    fn short(hash: &str) -> String {
        hash.chars().take(12).collect::<String>() + "…"
    }

    /// Refuse a page that continues a chain this wallet was never on.
    ///
    /// The page begins at `scan_from()`, so its first block is the block at
    /// `scanned_to` — the very block whose hash was recorded last time. Same
    /// height and a different hash is a reorg below the scan position, and
    /// applying the page would quietly merge two histories.
    ///
    /// This detects; it does not repair. Repair already exists in
    /// `reconcile_with`, and it is only sound from genesis, where absence means
    /// absence. So the honest move is to stop and say a rescan is needed rather
    /// than invent a second, subtly different rewind here.
    fn check_chain_continuity(&self, blocks: &[Block]) -> anyhow::Result<()> {
        if self.db.scanned_tip.is_empty() {
            anyhow::ensure!(
                !self.has_scanned_history()
                    || covers_canonical_history(blocks, self.db.birth_height, self.db.scanned_to, &self.db.outputs),
                "Wallet scan history has no canonical block anchor. An incremental page cannot validate old observations; preserve a backup and rebuild the scan."
            );
            return Ok(());
        }
        let Some(first) = blocks.first() else {
            return Ok(());
        };
        if first.header.height.0 != self.db.scanned_to {
            // Not the overlap block. A caller asking for a different range is
            // not evidence of a reorg, and guessing here would block honest
            // rescans that deliberately start lower.
            return Ok(());
        }
        self.check_scan_anchor(first)
    }

    /// Drop what the chain no longer contains, and un-confirm what it no longer
    /// confirms.
    ///
    /// Only ever called with a chain that starts at genesis, so absence here
    /// really means absence.
    fn reconcile_with(&mut self, blocks: &[Block], spent: &BTreeSet<[u8; 32]>) {
        let on_chain: BTreeSet<[u8; 32]> = blocks
            .iter()
            .flat_map(|b| b.body.outputs.iter())
            .map(|o| o.commit.0)
            .collect();

        // Outputs from blocks that lost a reorg. Keeping them would show a
        // balance no node agrees with, and coin selection would build
        // transactions nobody can accept.
        let before = self.db.outputs.len();
        let dropped: BTreeSet<[u8; 32]> = self
            .db
            .outputs
            .iter()
            .filter(|o| !on_chain.contains(&o.commit.0))
            .map(|o| o.commit.0)
            .collect();
        self.db.outputs.retain(|o| on_chain.contains(&o.commit.0));

        // An input that is no longer consumed is no longer spent. Without this
        // a coin stays invisible after the transaction spending it is undone.
        for o in self.db.outputs.iter_mut() {
            o.spent = spent.contains(&o.commit.0);
        }

        // History for outputs that no longer exist.
        self.db.history.retain(|e| match e.direction {
            Direction::Received | Direction::Mined => hex::decode(&e.txid)
                .ok()
                .and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok())
                .map(|c| !dropped.contains(&c))
                .unwrap_or(true),
            Direction::Sent => true,
        });

        // A send is confirmed by seeing its inputs consumed. If they are not
        // consumed any more, it is not confirmed any more — it is waiting to be
        // mined again, and saying otherwise is how a payment silently vanishes.
        for e in self
            .db
            .history
            .iter_mut()
            .filter(|e| e.direction == Direction::Sent && e.height.is_some())
        {
            let still_spent =
                !e.spent_commits.is_empty() && e.spent_commits.iter().all(|c| spent.contains(c));
            if !still_spent {
                e.height = None;
                // A reorg may revive an old payment. Keep its inputs reserved,
                // but do not send it again merely because the chain changed.
                e.quarantined = true;
            }
        }

        if before != self.db.outputs.len() {
            self.db.scanned_to = blocks.last().map(|b| b.header.height.0).unwrap_or(0);
        }
    }

    /// Sends that were confirmed and are not any more, newest first.
    ///
    /// A caller that still holds the transaction can resubmit these. Nothing
    /// else can: block bodies are aggregated, so a discarded block cannot be
    /// taken apart into the transactions it contained, and the node has no way
    /// to put them back in its own mempool.
    pub fn unconfirmed_sends(&self) -> Vec<&HistoryEntry> {
        self.db
            .history
            .iter()
            .filter(|e| e.direction == Direction::Sent && e.is_pending())
            .collect()
    }

    /// Unconfirmed sends this wallet can put back on the wire, newest first.
    ///
    /// The caller submits them; the wallet only remembers. Entries written
    /// before 0.8.2 have no stored transaction and are skipped — there is
    /// nothing to re-send, and pretending otherwise would be worse than saying
    /// so.
    pub fn resendable(&self) -> Vec<(String, Transaction)> {
        self.db
            .history
            .iter()
            // A payment restored from a backup is never re-broadcast on the
            // wallet's own initiative. See `HistoryEntry::quarantined`.
            .filter(|e| !e.quarantined)
            .filter(|e| e.direction == Direction::Sent && e.is_pending())
            .filter_map(|e| {
                let raw = e.raw.as_ref()?;
                let tx: Transaction = serde_json::from_str(raw).ok()?;
                Some((e.txid.clone(), tx))
            })
            .collect()
    }

    /// Mark every unconfirmed outgoing payment as restored from a backup.
    ///
    /// This only marks entries that are pending now. A full backup import must
    /// use [`Self::quarantine_imported_sends`] instead, because even a confirmed
    /// imported send can become pending after a reorg.
    ///
    /// Unresolved payment inputs remain unavailable independently of the
    /// chain's spent flags. Returns how many entries were newly marked.
    pub fn quarantine_pending_sends(&mut self) -> anyhow::Result<usize> {
        let mut marked = 0;
        for entry in self.db.history.iter_mut() {
            if entry.direction == Direction::Sent && entry.is_pending() && !entry.quarantined {
                entry.quarantined = true;
                marked += 1;
            }
        }
        if marked > 0 {
            self.save()?;
        }
        Ok(marked)
    }

    /// Withhold every imported outgoing payment, including confirmed sends
    /// that a later reorg could make pending again. Never clears an existing
    /// mark. Returns the TOTAL unresolved imported sends, including marks
    /// carried by a backup of a previously restored wallet.
    pub fn quarantine_imported_sends(&mut self) -> anyhow::Result<usize> {
        let mut changed = false;
        for entry in &mut self.db.history {
            if entry.direction == Direction::Sent && !entry.quarantined {
                entry.quarantined = true;
                changed = true;
            }
        }
        if changed {
            self.save()?;
        }
        Ok(self.quarantined().len())
    }

    /// Payments a restored backup left unresolved, for the owner to look at.
    pub fn quarantined(&self) -> Vec<&HistoryEntry> {
        self.db
            .history
            .iter()
            .filter(|e| e.needs_owner_decision())
            .collect()
    }

    /// Balance split into spendable, immature and pending-outgoing.
    ///
    /// `tip_height` and `maturity` come from the node, so the wallet never
    /// guesses whether a coinbase can be spent yet.
    pub fn balances(&self, tip_height: u64, maturity: u64) -> Balances {
        let mut b = Balances::default();
        let pending = self.pending_input_commits();
        for o in self.db.outputs.iter().filter(|o| !o.spent) {
            if self.is_reserved(&o.commit) || pending.contains(&o.commit.0) {
                continue;
            }
            if o.is_coinbase && tip_height < o.height.saturating_add(maturity) {
                b.immature = b.immature.saturating_add(o.value);
            } else {
                b.available = b.available.saturating_add(o.value);
            }
        }
        b.pending_out = self
            .db
            .history
            .iter()
            .filter(|e| e.is_pending() && e.direction == Direction::Sent)
            .map(|e| e.amount.saturating_add(e.fee))
            .sum();
        b
    }

    /// Blocks remaining until the given output matures, if it is immature.
    pub fn blocks_until_mature(
        &self,
        o: &OwnedOutput,
        tip_height: u64,
        maturity: u64,
    ) -> Option<u64> {
        if !o.is_coinbase {
            return None;
        }
        let ready_at = o.height.saturating_add(maturity);
        (tip_height < ready_at).then(|| ready_at - tip_height)
    }

    pub fn history(&self) -> &[HistoryEntry] {
        &self.db.history
    }

    pub fn has_reservations(&self) -> bool {
        !self.db.reserved.is_empty()
    }

    // ------------------------------------------------------------- the till ---
    //
    // Everything below reads only what a view key can see. Nothing here
    // touches a key, signs anything, or moves a coin: a till that could spend
    // is a spending machine left on a shop counter.

    pub fn invoices(&self) -> &[counter::Invoice] {
        &self.db.invoices
    }

    /// Record a new invoice.
    ///
    /// The reference must be new. Two invoices sharing one reference would be
    /// settled by the same payment, which is the ambiguity the whole matching
    /// rule exists to avoid — so it is refused at the point where it can still
    /// be corrected rather than discovered at the counter.
    pub fn add_invoice(&mut self, mut invoice: counter::Invoice) -> anyhow::Result<()> {
        invoice.reference = invoice.reference.trim().to_owned();
        invoice.description = invoice.description.trim().to_owned();
        invoice.check().map_err(|e| anyhow::anyhow!(e))?;
        anyhow::ensure!(
            !self
                .db
                .invoices
                .iter()
                .any(|i| i.reference == invoice.reference),
            "This till already has an invoice with the reference {}. Two invoices \
             sharing one reference would both be settled by the same payment.",
            invoice.reference,
        );
        anyhow::ensure!(
            self.db.invoices.len() < counter::MAX_INVOICES,
            "This till is holding {} invoices, which is as many as it keeps. \
             Remove some that are settled.",
            counter::MAX_INVOICES,
        );
        self.db.invoices.push(invoice);
        self.save()
    }

    /// Close an invoice by hand, with the merchant's reason.
    ///
    /// Does not invent a payment: `received_darks` stays at whatever really
    /// arrived, and the takings total ignores it.
    pub fn close_invoice(&mut self, reference: &str, note: &str) -> anyhow::Result<()> {
        let note = note.trim();
        anyhow::ensure!(
            !note.is_empty(),
            "Say why this is closed. A till with unexplained closures cannot be \
             reconciled at the end of the day."
        );
        let invoice = self
            .db
            .invoices
            .iter_mut()
            .find(|i| i.reference == reference.trim())
            .context("no invoice with that reference")?;
        invoice.closed_note = Some(note.to_owned());
        self.save()
    }

    pub fn remove_invoice(&mut self, reference: &str) -> anyhow::Result<()> {
        let before = self.db.invoices.len();
        self.db.invoices.retain(|i| i.reference != reference.trim());
        anyhow::ensure!(
            self.db.invoices.len() < before,
            "no invoice with that reference"
        );
        self.save()
    }

    /// Incoming payments as a till sees them.
    fn incoming(&self) -> Vec<counter::Incoming> {
        self.db
            .history
            .iter()
            .filter(|e| e.direction == Direction::Received)
            .map(|e| counter::Incoming {
                amount_darks: e.amount,
                memo: e.memo.clone(),
                height: e.height,
                timestamp: e.timestamp,
                reference_id: e.txid.clone(),
            })
            .collect()
    }

    /// Where every invoice stands, in the order they were written.
    pub fn till(&self, now_unix: u64) -> Vec<(counter::Invoice, counter::InvoiceStatus)> {
        let payments = self.incoming();
        self.db
            .invoices
            .iter()
            .map(|i| (i.clone(), counter::status(i, &payments, now_unix)))
            .collect()
    }

    /// Spendable outputs, respecting coinbase maturity.
    pub fn spendable_outputs(&self, tip_height: u64, maturity: u64) -> Vec<&OwnedOutput> {
        let pending = self.pending_input_commits();
        self.db
            .outputs
            .iter()
            .filter(|o| !o.spent)
            .filter(|o| !pending.contains(&o.commit.0))
            .filter(|o| !o.is_coinbase || tip_height >= o.height.saturating_add(maturity))
            .collect()
    }

    /// Pick the fewest outputs that cover `target`, largest first.
    ///
    /// `tip_height`/`maturity` of 0 means "ignore maturity" — used by the CLI,
    /// where the node re-checks anyway.
    pub fn select_coins_at(
        &self,
        target: u64,
        tip_height: u64,
        maturity: u64,
    ) -> anyhow::Result<Vec<Spendable>> {
        let pending = self.pending_input_commits();
        let eligible = self
            .db
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, o)| !o.spent)
            .filter(|(_, o)| !pending.contains(&o.commit.0))
            .filter(|(_, o)| !self.is_reserved(&o.commit))
            .filter(|(_, o)| {
                maturity == 0 || !o.is_coinbase || tip_height >= o.height.saturating_add(maturity)
            })
            .map(|(index, o)| (index, o.value));
        let (available_total, selected) = coin_selection::bounded_largest(eligible, MAX_INPUTS);

        let mut chosen = Vec::new();
        let mut total = 0u64;
        for index in selected {
            if total >= target {
                break;
            }
            let o = &self.db.outputs[index];
            total = total.saturating_add(o.value);
            chosen.push(o.to_spendable(&self.keys)?);
        }

        if total < target {
            if available_total >= target {
                bail!(
                    "This payment would need more than {} coins (inputs), the most one transaction may spend. Your balance is spread over many small outputs, such as mining rewards. Send a smaller amount first, or send several payments in parts.",
                    MAX_INPUTS
                );
            }
            bail!(
                "insufficient funds: have {}, need {}",
                Amount(available_total),
                Amount(target)
            );
        }
        Ok(chosen)
    }

    pub fn select_coins(&self, target: u64) -> anyhow::Result<Vec<Spendable>> {
        self.select_coins_at(target, 0, 0)
    }

    fn is_reserved(&self, commit: &Commitment) -> bool {
        let h = commit.to_hex();
        self.db.reserved.iter().any(|r| r == &h)
    }

    /// A chain scan can establish that an input is currently unspent, not
    /// that an already signed payment has been cancelled. Keep those inputs
    /// unavailable until the pending entry is actually resolved, whether it
    /// is a live retry or a quarantined backup import.
    fn pending_input_commits(&self) -> BTreeSet<[u8; 32]> {
        self.db
            .history
            .iter()
            .filter(|entry| entry.direction == Direction::Sent && entry.is_pending())
            .flat_map(|entry| entry.spent_commits.iter().copied())
            .collect()
    }

    /// Hold these outputs for a swap. A later ordinary payment will not
    /// select them. Mutation test: drop the filter in `select_coins_at` and
    /// `reserved_output_is_not_spent_as_a_normal_payment` fails.
    pub fn reserve_commits(&mut self, hexes: &[String]) -> anyhow::Result<()> {
        let before = self.db.reserved.clone();
        for h in hexes {
            if !self.db.reserved.contains(h) {
                self.db.reserved.push(h.clone());
            }
        }
        if let Err(error) = self.save() {
            self.db.reserved = before;
            return Err(error);
        }
        Ok(())
    }

    pub fn release_commits(&mut self, hexes: &[String]) -> anyhow::Result<()> {
        let before = self.db.reserved.clone();
        self.db.reserved.retain(|r| !hexes.contains(r));
        if let Err(error) = self.save() {
            self.db.reserved = before;
            return Err(error);
        }
        Ok(())
    }

    /// Commit hexes of the coins a swap of `target` darks would consume.
    pub fn pick_commit_hexes_at(
        &self,
        target: u64,
        tip_height: u64,
        maturity: u64,
    ) -> anyhow::Result<Vec<String>> {
        Ok(self
            .select_coins_at(target, tip_height, maturity)?
            .into_iter()
            .map(|s| s.commit.to_hex())
            .collect())
    }

    /// Spend specific outputs, including ones currently reserved for a swap.
    // Explicit chain height and maturity keep reserved-output spending on the
    // same validation path as ordinary payments.
    #[allow(clippy::too_many_arguments)]
    pub fn create_payment_from_commits_at(
        &self,
        commits: &[String],
        to: &Address,
        amount: u64,
        fee: u64,
        memo: &str,
        tip_height: u64,
        maturity: u64,
    ) -> anyhow::Result<Transaction> {
        let wanted: BTreeSet<String> = commits.iter().cloned().collect();
        let pending = self.pending_input_commits();
        let mut inputs = Vec::new();
        let mut total = 0u64;
        for o in &self.db.outputs {
            if o.spent || pending.contains(&o.commit.0) || !wanted.contains(&o.commit.to_hex()) {
                continue;
            }
            if maturity != 0 && o.is_coinbase && tip_height < o.height.saturating_add(maturity) {
                bail!("a reserved coinbase is still immature");
            }
            total = total.saturating_add(o.value);
            inputs.push(o.to_spendable(&self.keys)?);
        }
        let target = amount.checked_add(fee).context("amount overflow")?;
        if total < target {
            bail!("reserved outputs cover {total}, need {target}");
        }
        Ok(build_transfer_with(
            &self.keys,
            &inputs,
            &[Payment {
                to: *to,
                amount,
                memo: memo.to_string(),
            }],
            fee,
            &self.address(),
            0,
            self.network.proof_context(),
            self.build_rules(tip_height),
        )?)
    }

    /// Transaction rules for a payment built at `tip_height`.
    ///
    /// The binding fields are always attached; a kernel offset only once the
    /// next block is known to be at or past the fork. A caller that does not
    /// know the height passes 0 and gets a transaction valid on both sides.
    fn build_rules(&self, tip_height: u64) -> nightfall_ledger::BuildRules {
        if tip_height == 0 {
            return nightfall_ledger::BuildRules::default();
        }
        nightfall_ledger::BuildRules::for_height(self.network, tip_height.saturating_add(1))
    }

    #[cfg(test)]
    pub fn test_insert_output(&mut self, o: OwnedOutput) {
        self.db.outputs.push(o);
    }

    /// Build a signed transaction paying `amount` to `to`.
    pub fn create_payment(
        &self,
        to: &Address,
        amount: u64,
        fee: u64,
        memo: &str,
    ) -> anyhow::Result<Transaction> {
        self.create_payment_at(to, amount, fee, memo, 0, 0)
    }

    /// As [`Self::create_payment`], but refuses to select immature coinbase
    /// outputs so the node cannot reject our own transaction.
    pub fn create_payment_at(
        &self,
        to: &Address,
        amount: u64,
        fee: u64,
        memo: &str,
        tip_height: u64,
        maturity: u64,
    ) -> anyhow::Result<Transaction> {
        let target = amount.checked_add(fee).context("amount overflow")?;
        let inputs = self.select_coins_at(target, tip_height, maturity)?;
        let tx = build_transfer_with(
            &self.keys,
            &inputs,
            &[Payment {
                to: *to,
                amount,
                memo: memo.to_string(),
            }],
            fee,
            &self.address(),
            0,
            self.network.proof_context(),
            self.build_rules(tip_height),
        )?;
        Ok(tx)
    }

    /// Mark the inputs of a broadcast transaction as spent so they are not
    /// selected again before the next sync, and record it in the history as
    /// pending.
    pub fn mark_pending_spend(&mut self, tx: &Transaction) -> anyhow::Result<()> {
        self.record_send(tx, 0, String::new())
    }

    /// Record a broadcast payment. `amount` is what the recipient gets; the fee
    /// is read from the transaction's kernels.
    pub fn record_send(
        &mut self,
        tx: &Transaction,
        amount: u64,
        memo: String,
    ) -> anyhow::Result<()> {
        self.record_send_at(tx, amount, memo, unix_secs())
    }

    /// Like [`Self::record_send`], but the caller supplies the timestamp.
    ///
    /// `SystemTime::now()` is not implemented on `wasm32-unknown-unknown` and
    /// aborts the browser wallet after the proofs already succeeded.
    pub fn record_send_at(
        &mut self,
        tx: &Transaction,
        amount: u64,
        memo: String,
        timestamp: u64,
    ) -> anyhow::Result<()> {
        let spent: BTreeSet<[u8; 32]> = tx.inputs.iter().map(|i| i.commit.0).collect();
        for o in self.db.outputs.iter_mut() {
            if spent.contains(&o.commit.0) {
                o.spent = true;
            }
        }
        let txid = tx.txid().to_hex();
        if !self.db.history.iter().any(|e| e.txid == txid) {
            self.db.history.insert(
                0,
                HistoryEntry {
                    direction: Direction::Sent,
                    amount,
                    fee: tx.total_fee(),
                    memo,
                    height: None,
                    txid,
                    timestamp,
                    spent_commits: tx.inputs.iter().map(|i| i.commit.0).collect(),
                    raw: serde_json::to_string(tx).ok(),
                    // This wallet is making the payment right now, so it owns
                    // the decision to keep trying until a block takes it.
                    quarantined: false,
                    failed: false,
                },
            );
        }
        self.save()
    }

    /// Sends whose inputs were consumed by some other transaction: never
    /// confirmed, never re-sent, kept in the history as failed — the coins
    /// went elsewhere (audit R07).
    fn mark_conflicted(&mut self, txids: &[String]) {
        for e in
            self.db.history.iter_mut().filter(|e| {
                e.is_pending() && e.direction == Direction::Sent && txids.contains(&e.txid)
            })
        {
            e.failed = true;
        }
    }

    /// Forget everything discovered and rescan.
    ///
    /// Rescans from the birth height, not from genesis: below it there is
    /// provably nothing to find, so scanning there is only a way to spend
    /// time. Pass `0` as the birth height at creation for a wallet that should
    /// always rescan the whole chain.
    pub fn reset_scan(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.has_swap_recovery(),
            "Swap recovery records exist; reconcile them before resetting wallet state. Nothing was changed."
        );
        let birth = self.db.birth_height;
        self.db = WalletFile {
            birth_height: birth,
            scanned_to: birth,
            invoices: std::mem::take(&mut self.db.invoices),
            air_signed: std::mem::take(&mut self.db.air_signed),
            ..Default::default()
        };
        self.save()
    }

    /// Sign once per request. The reservation and exact answer are committed
    /// together; repeating a request cannot select another set of inputs.
    pub fn prepare_air_payment(
        &mut self,
        intent: &air::Intent,
        maturity: u64,
        now: u64,
    ) -> anyhow::Result<Transaction> {
        let canonical = air::Intent::parse(&intent.to_text())?;
        let intent = &canonical;
        intent.check(self.network, now)?;
        let text = intent.to_text();
        if let Some(saved) = self.db.air_signed.get(&intent.nonce) {
            anyhow::ensure!(
                saved.intent == text,
                "This Air nonce was already used for a different request."
            );
            return Ok(serde_json::from_str(&saved.raw)?);
        }
        anyhow::ensure!(
            self.db.air_signed.len() < 4096,
            "Air signing history is full. No new payment was signed."
        );
        anyhow::ensure!(intent.to != self.address(), "That is your own address.");
        let plain = zeroize::Zeroizing::new(self.export_state()?);
        let mut candidate = Self::import_state(&plain)?;
        let tx = candidate.create_payment_at(
            &intent.to,
            intent.amount_darks,
            intent.fee_darks,
            "",
            intent.tip_height,
            maturity,
        )?;
        // Before anything is reserved or remembered: a payment the network
        // will never relay must not be signed, or its inputs stay reserved
        // and repeating the request returns the same refused transaction
        // (audit U05). Same floor the node applies; nothing was changed yet.
        let need = nightfall_consensus::min_relay_fee(&tx);
        anyhow::ensure!(
            intent.fee_darks >= need,
            "The fee in this Air request ({}) is below what the network relays ({}). Nothing was signed.",
            intent.fee_darks,
            need
        );
        candidate.record_send(&tx, intent.amount_darks, String::new())?;
        candidate.db.air_signed.insert(
            intent.nonce.clone(),
            AirSignature {
                intent: text,
                raw: serde_json::to_string(&tx)?,
            },
        );
        self.adopt_scan_state(candidate)?;
        Ok(tx)
    }
}

/// Create a wallet folder owner-only (0700 on Unix). An existing folder is
/// left as it is — it may be a data folder shared with the node.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Write `bytes` to a file that is owner-only (0600 on Unix) from creation
/// on, and on disk before the call returns.
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}

fn unix_secs() -> u64 {
    // wasm32-unknown-unknown has no clock. SystemTime::now() panics there
    // (Safari reports that as "Unreachable code" in build_send).
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nightfall_ledger::{build_coinbase, BlockBody, LedgerState};
    use nightfall_types::{Height, DARKS_PER_NIGHT};

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "nf-wallet-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn new_wallet_writes_a_protected_seed() {
        let d = tmpdir("seed");
        let w = Wallet::open(&d, NetworkId::Devnet, "test.seed").unwrap();
        assert!(w.seed_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&w.seed_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn reopening_recovers_the_same_address() {
        let d = tmpdir("reopen");
        let a = Wallet::open(&d, NetworkId::Devnet, "w.seed")
            .unwrap()
            .address_string();
        let b = Wallet::open(&d, NetworkId::Devnet, "w.seed")
            .unwrap()
            .address_string();
        assert_eq!(a, b);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_fresh_wallet_starts_at_genesis_unless_told_otherwise() {
        let d = tmpdir("birth-default");
        let w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        assert_eq!(w.birth_height(), 0);
        assert_eq!(w.scan_from(), 0);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_birth_height_survives_reopening() {
        // The height is written at creation. If it were only held in memory,
        // the second run would rescan the entire chain — which is the exact
        // cost this field exists to avoid.
        let d = tmpdir("birth-persist");
        let created = Wallet::create_at_height(&d, NetworkId::Devnet, "w.seed", 5_000).unwrap();
        assert_eq!(created.birth_height(), 5_000);
        assert_eq!(created.scan_from(), 5_000);
        drop(created);

        let reopened = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        assert_eq!(reopened.birth_height(), 5_000);
        assert_eq!(reopened.scan_from(), 5_000);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn reopening_cannot_move_the_birth_height() {
        // Lowering it would claim blocks were scanned that never were;
        // raising it would skip blocks that may hold coins. Neither is a
        // reopen's business.
        let d = tmpdir("birth-fixed");
        Wallet::create_at_height(&d, NetworkId::Devnet, "w.seed", 900).unwrap();
        let again = Wallet::create_at_height(&d, NetworkId::Devnet, "w.seed", 100).unwrap();
        assert_eq!(again.birth_height(), 900);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_rescan_returns_to_the_birth_height_not_to_genesis() {
        let d = tmpdir("birth-reset");
        let mut w = Wallet::create_at_height(&d, NetworkId::Devnet, "w.seed", 4_242).unwrap();
        w.reset_scan().unwrap();
        assert_eq!(w.birth_height(), 4_242);
        assert_eq!(w.scan_from(), 4_242);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_phrase_restores_the_same_wallet() {
        let d1 = tmpdir("phrase-a");
        let original = Wallet::open(&d1, NetworkId::Devnet, "w.seed").unwrap();
        let phrase = original.recovery_phrase();
        let address = original.address_string();

        let d2 = tmpdir("phrase-b");
        let restored =
            Wallet::restore_from_phrase(&d2, NetworkId::Devnet, "w.seed", &phrase, 1_234).unwrap();

        assert_eq!(restored.address_string(), address);
        assert_eq!(restored.birth_height(), 1_234);

        fs::remove_dir_all(&d1).ok();
        fs::remove_dir_all(&d2).ok();
    }

    #[test]
    fn restoring_over_an_existing_seed_is_refused() {
        // Silently overwriting a seed file is how a wallet destroys funds it
        // was trusted with. Refuse and let the caller decide.
        let d = tmpdir("phrase-clobber");
        let existing = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let other = WalletKeys::generate().to_mnemonic();
        let before = existing.address_string();
        drop(existing);

        assert!(Wallet::restore_from_phrase(&d, NetworkId::Devnet, "w.seed", &other, 0).is_err());
        assert_eq!(
            Wallet::open(&d, NetworkId::Devnet, "w.seed")
                .unwrap()
                .address_string(),
            before,
            "the original seed must be untouched"
        );
        fs::remove_dir_all(&d).ok();
    }

    /// An incremental scan must notice that the chain moved under it.
    ///
    /// `reconcile_with` already repairs a reorg, but only on a rescan from
    /// genesis. Nothing detected that the rescan was needed: the wallet
    /// resumed at a height, the node offered a different block at that height,
    /// and the two histories were silently merged — coins from the discarded
    /// branch stayed spendable and undone payments stayed "confirmed".
    #[test]
    fn a_page_from_a_different_chain_is_refused_not_merged() {
        let d = tmpdir("reorg-detect");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;

        let mk = |owner: &Address, height: u64, nonce: u64| {
            let cb = build_coinbase(owner, reward, height, ctx).unwrap();
            let body = BlockBody::aggregate(&[cb]);
            let mut ledger = LedgerState::genesis();
            ledger
                .apply_block(&body, Height(height), reward, ctx)
                .unwrap();
            Block {
                header: nightfall_consensus::BlockHeader {
                    version: nightfall_types::PROTOCOL_VERSION,
                    height: Height(height),
                    prev_hash: nightfall_types::Hash256::ZERO,
                    body_root: body.hash(),
                    utxo_root: ledger.utxo_root(),
                    kernel_sum: ledger.kernel_sum(),
                    timestamp_unix: 1_800_000_000 + height + nonce,
                    difficulty: 1,
                    nonce,
                    reward_darks: reward,
                },
                body,
            }
        };

        let mine = w.address();
        let first = mk(&mine, 7, 1);
        w.scan_blocks(std::slice::from_ref(&first)).unwrap();
        assert_eq!(w.scanned_to(), 7);
        assert_eq!(w.outputs().len(), 1);

        // The next page starts at the scan position, as sync_from_node builds
        // it — but height 7 is a different block now. Same height, different
        // chain.
        let replaced = mk(&mine, 7, 2);
        assert_ne!(replaced.hash(), first.hash(), "fixture must differ");
        let err = w
            .scan_blocks(&[replaced])
            .expect_err("a page from another chain must not be applied");
        let msg = err.to_string();
        assert!(
            msg.contains("chain changed below the scan position"),
            "the refusal must say what happened, got: {msg}"
        );

        // And it must refuse rather than half-apply: nothing moved.
        assert_eq!(w.scanned_to(), 7);
        assert_eq!(w.outputs().len(), 1);

        // The same page on the same chain still works — the check must not be
        // a blanket ban on rescanning the overlap block.
        assert_eq!(w.scan_blocks(&[first]).unwrap(), 0);
    }

    /// A fresh wallet's requested birth position is not historical scan data.
    #[test]
    fn an_unknown_anchor_does_not_block_the_first_scan() {
        let d = tmpdir("reorg-legacy");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;

        // A new wallet requested a starting height but observed no blocks yet.
        w.db.birth_height = 5;
        w.db.scanned_to = 5;
        w.db.scanned_tip = String::new();

        let cb = build_coinbase(&w.address(), reward, 5, ctx).unwrap();
        let body = BlockBody::aggregate(&[cb]);
        let mut ledger = LedgerState::genesis();
        ledger.apply_block(&body, Height(5), reward, ctx).unwrap();
        let block = Block {
            header: nightfall_consensus::BlockHeader {
                version: nightfall_types::PROTOCOL_VERSION,
                height: Height(5),
                prev_hash: nightfall_types::Hash256::ZERO,
                body_root: body.hash(),
                utxo_root: ledger.utxo_root(),
                kernel_sum: ledger.kernel_sum(),
                timestamp_unix: 1_800_000_005,
                difficulty: 1,
                nonce: 5,
                reward_darks: reward,
            },
            body,
        };

        w.scan_blocks(std::slice::from_ref(&block))
            .expect("an unknown anchor must not stop the scan");
        // …and from now on the check is armed.
        assert_eq!(w.db.scanned_tip, block.hash().to_hex());
    }

    #[test]
    fn historical_wallet_without_anchor_cannot_adopt_a_new_chain_incrementally() {
        let network = NetworkId::Devnet;
        let keys = WalletKeys::from_seed([0; 32]);
        let mut chain = nightfall_consensus::Chain::new_fair(network).unwrap();
        for time in 1_800_000_000..1_800_000_003 {
            chain.mine_block(&keys.address(), vec![], time).unwrap();
        }
        let blocks = chain.blocks_from(0, usize::MAX);
        let mut wallet = Wallet::in_memory(network, keys, 0);
        wallet.scan_blocks(&blocks).unwrap();
        assert!(!wallet.outputs().is_empty());
        let mut legacy: serde_json::Value =
            serde_json::from_str(&wallet.export_state().unwrap()).unwrap();
        legacy["db"].as_object_mut().unwrap().remove("scanned_tip");
        let mut restored = Wallet::import_state(&legacy.to_string()).unwrap();
        let before = restored.export_state().unwrap();
        let mut replaced = blocks.last().unwrap().clone();
        replaced.header.nonce += 1;
        assert!(restored.check_scan_anchor(&replaced).is_err());
        assert!(restored.scan_blocks(&[replaced]).is_err());
        assert_eq!(restored.export_state().unwrap(), before);
        // Even an empty historical scan must not assume earlier replacement
        // blocks contain no newly received funds.
        restored.db.outputs.clear();
        restored.db.history.clear();
        assert!(restored.has_scanned_history());
        assert!(restored.scan_blocks(&blocks[blocks.len() - 1..]).is_err());
        // Complete canonical history may establish provenance and re-add data.
        restored.scan_blocks(&blocks).unwrap();
        restored.check_scan_anchor(blocks.last().unwrap()).unwrap();
    }

    /// The upgrade path out of "no anchor": one canonical pass, then normal
    /// paging, with the balance intact on both sides of it.
    ///
    /// Every wallet written before the anchor existed lands here, so this is
    /// not an edge case — it is what the first launch of 1.0.0 does to a 0.9.5
    /// wallet. The sibling test above pins that an *incremental* page is
    /// refused. That refusal is right, and on its own it left the scan frozen
    /// for good: the only way it is not a dead end is if something offers the
    /// canonical range instead, which is what `needs_canonical_pass` is for.
    #[test]
    fn a_wallet_without_an_anchor_recovers_from_one_canonical_pass() {
        let network = NetworkId::Devnet;
        let keys = WalletKeys::from_seed([3; 32]);
        let mut chain = nightfall_consensus::Chain::new_fair(network).unwrap();
        for time in 1_800_000_000..1_800_000_006 {
            chain.mine_block(&keys.address(), vec![], time).unwrap();
        }
        let all = chain.blocks_from(0, usize::MAX);

        // A wallet that scanned part of the chain under an older version:
        // real observations, no anchor.
        let mut wallet = Wallet::in_memory(network, keys.clone(), 0);
        wallet.scan_blocks(&all[..4]).unwrap();
        let balance_before = wallet.outputs().len();
        assert!(balance_before > 0);
        let mut legacy: serde_json::Value =
            serde_json::from_str(&wallet.export_state().unwrap()).unwrap();
        legacy["db"].as_object_mut().unwrap().remove("scanned_tip");
        let mut old = Wallet::import_state(&legacy.to_string()).unwrap();

        assert!(
            old.needs_canonical_pass(),
            "a wallet with history and no anchor is exactly the case that needs the pass"
        );
        // What the app used to do, every thirty seconds, forever.
        assert!(
            old.scan_blocks(&all[3..]).is_err(),
            "an incremental page must still be refused"
        );

        // What it does now: ask from the birth height instead.
        let (from, _size) = (old.birth_height(), usize::MAX);
        old.scan_blocks(&chain.blocks_from(from, usize::MAX))
            .unwrap();

        assert!(!old.needs_canonical_pass(), "the pass must leave an anchor");
        assert_eq!(old.scanned_to(), all.last().unwrap().header.height.0);
        old.check_scan_anchor(all.last().unwrap()).unwrap();

        // The coins survived the repair rather than being rediscovered twice.
        let fresh = {
            let mut w = Wallet::in_memory(network, keys, 0);
            w.scan_blocks(&all).unwrap();
            w
        };
        assert_eq!(old.outputs().len(), fresh.outputs().len());
        assert_eq!(
            old.outputs().iter().map(|o| o.value).sum::<u64>(),
            fresh.outputs().iter().map(|o| o.value).sum::<u64>(),
        );

        // And from here it is an ordinary wallet: incremental pages work.
        chain
            .mine_block(&old.address(), vec![], 1_800_000_006)
            .unwrap();
        let next = chain.blocks_from(old.scan_from(), usize::MAX);
        old.scan_blocks(&next).unwrap();
    }

    /// Reading the chain in pages must land in the same place as one big read.
    ///
    /// `sync_from_node` used to ask for every block at once, which copies the
    /// whole chain into memory before scanning a single output. It now walks
    /// pages, and each page restarts at the scan position — so the block that
    /// ended the previous page is handed to the wallet a second time. That
    /// overlap is what arms the reorg anchor, and it must cost nothing: the
    /// coin in it may not be counted twice, and the balance may not drift.
    #[test]
    fn scanning_in_overlapping_pages_matches_scanning_all_at_once() {
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;

        let whole = tmpdir("page-whole");
        let paged = tmpdir("page-paged");
        let a = Wallet::open(&whole, NetworkId::Devnet, "w.seed").unwrap();
        let phrase = a.recovery_phrase();
        let mut a = a;
        // The same wallet twice, so both see the same coins.
        let mut b =
            Wallet::restore_from_phrase(&paged, NetworkId::Devnet, "w.seed", &phrase, 0).unwrap();
        assert_eq!(a.address_string(), b.address_string());

        let chain: Vec<Block> = (0..10u64)
            .map(|height| {
                let cb = build_coinbase(&a.address(), reward, height, ctx).unwrap();
                let body = BlockBody::aggregate(&[cb]);
                let mut ledger = LedgerState::genesis();
                ledger
                    .apply_block(&body, Height(height), reward, ctx)
                    .unwrap();
                Block {
                    header: nightfall_consensus::BlockHeader {
                        version: nightfall_types::PROTOCOL_VERSION,
                        height: Height(height),
                        prev_hash: nightfall_types::Hash256::ZERO,
                        body_root: body.hash(),
                        utxo_root: ledger.utxo_root(),
                        kernel_sum: ledger.kernel_sum(),
                        timestamp_unix: 1_800_000_000 + height,
                        difficulty: 1,
                        nonce: height,
                        reward_darks: reward,
                    },
                    body,
                }
            })
            .collect();

        let at_once = a.scan_blocks(&chain).unwrap();

        // Exactly the loop in `WalletState::sync_from_node`, at a size a test
        // can afford: page from the scan position, stop when a page runs short.
        const PAGE: usize = 3;
        let mut in_pages = 0u32;
        let mut rounds = 0;
        loop {
            let from = b.scan_from();
            let page: Vec<Block> = chain
                .iter()
                .filter(|blk| blk.header.height.0 >= from)
                .take(PAGE)
                .cloned()
                .collect();
            if page.is_empty() {
                break;
            }
            let was_full = page.len() == PAGE;
            in_pages += b.scan_blocks(&page).unwrap();
            rounds += 1;
            assert!(rounds < 20, "the page loop must terminate");
            if !was_full {
                break;
            }
            assert!(
                b.scan_from() > from,
                "a full page must move the scan position"
            );
        }

        assert!(rounds > 1, "the fixture must actually need several pages");
        assert_eq!(
            in_pages, at_once,
            "the overlap block must not be counted a second time"
        );
        assert_eq!(a.scanned_to(), b.scanned_to(), "same scan position");
        assert_eq!(
            a.outputs().len(),
            b.outputs().len(),
            "same coins, no duplicates from the overlap"
        );
        assert_eq!(
            a.balances(9, 0).available,
            b.balances(9, 0).available,
            "same balance"
        );

        fs::remove_dir_all(&whole).ok();
        fs::remove_dir_all(&paged).ok();
    }

    /// A reorg that discards a block must discard what it contained.
    ///
    /// Before this, a coin received in a block that lost a reorg stayed in the
    /// wallet as spendable balance no node would accept, and a payment that had
    /// been undone still read "confirmed".
    #[test]
    fn a_discarded_block_takes_its_outputs_with_it() {
        let d = tmpdir("reorg-drop");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;

        let mk = |w: &Wallet, height: u64| {
            let cb = build_coinbase(&w.address(), reward, height, ctx).unwrap();
            let body = BlockBody::aggregate(&[cb]);
            let mut ledger = LedgerState::genesis();
            ledger
                .apply_block(&body, Height(height), reward, ctx)
                .unwrap();
            Block {
                header: nightfall_consensus::BlockHeader {
                    version: nightfall_types::PROTOCOL_VERSION,
                    height: Height(height),
                    prev_hash: nightfall_types::Hash256::ZERO,
                    body_root: body.hash(),
                    utxo_root: ledger.utxo_root(),
                    kernel_sum: ledger.kernel_sum(),
                    timestamp_unix: 1_800_000_000 + height,
                    difficulty: 1,
                    nonce: height,
                    reward_darks: reward,
                },
                body,
            }
        };

        // Two blocks, both ours.
        let a = mk(&w, 0);
        let b = mk(&w, 1);
        w.scan_blocks(&[a.clone(), b]).unwrap();
        assert_eq!(w.outputs().len(), 2);
        assert_eq!(w.balance().darks(), 2 * reward);

        // A reorg replaces height 1 with a block that is not ours. Rescanning
        // the canonical chain from genesis must let the old coin go.
        let stranger = WalletKeys::generate();
        let cb = build_coinbase(&stranger.address(), reward, 1, ctx).unwrap();
        let body = BlockBody::aggregate(&[cb]);
        let mut ledger = LedgerState::genesis();
        ledger.apply_block(&body, Height(1), reward, ctx).unwrap();
        let b2 = Block {
            header: nightfall_consensus::BlockHeader {
                version: nightfall_types::PROTOCOL_VERSION,
                height: Height(1),
                prev_hash: nightfall_types::Hash256::ZERO,
                body_root: body.hash(),
                utxo_root: ledger.utxo_root(),
                kernel_sum: ledger.kernel_sum(),
                timestamp_unix: 1_800_000_099,
                difficulty: 1,
                nonce: 99,
                reward_darks: reward,
            },
            body,
        };

        w.scan_blocks(&[a, b2]).unwrap();
        assert_eq!(w.outputs().len(), 1, "the replaced block's output must go");
        assert_eq!(
            w.balance().darks(),
            reward,
            "balance must not include a coin the chain no longer has"
        );
        fs::remove_dir_all(&d).ok();
    }

    /// The CLI fetches 128-block pages. Reconcile used to fire on any slice
    /// whose first block was height 0, so page one wiped every later output.
    /// A sync that stopped there — or a caller that re-scanned only genesis —
    /// lost those coins until something happened to look at them again.
    #[test]
    fn a_partial_page_from_genesis_does_not_drop_later_outputs() {
        let d = tmpdir("partial-page");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;

        let mk = |w: &Wallet, height: u64| {
            let cb = build_coinbase(&w.address(), reward, height, ctx).unwrap();
            let body = BlockBody::aggregate(&[cb]);
            let mut ledger = LedgerState::genesis();
            ledger
                .apply_block(&body, Height(height), reward, ctx)
                .unwrap();
            Block {
                header: nightfall_consensus::BlockHeader {
                    version: nightfall_types::PROTOCOL_VERSION,
                    height: Height(height),
                    prev_hash: nightfall_types::Hash256::ZERO,
                    body_root: body.hash(),
                    utxo_root: ledger.utxo_root(),
                    kernel_sum: ledger.kernel_sum(),
                    timestamp_unix: 1_800_000_000 + height,
                    difficulty: 1,
                    nonce: height,
                    reward_darks: reward,
                },
                body,
            }
        };

        let a = mk(&w, 0);
        let b = mk(&w, 1);
        w.scan_blocks(&[a.clone(), b]).unwrap();
        assert_eq!(w.outputs().len(), 2);
        assert_eq!(w.balance().darks(), 2 * reward);

        // Same first page, nothing after it. The later coin must stay.
        w.scan_blocks(&[a]).unwrap();
        assert_eq!(
            w.outputs().len(),
            2,
            "a genesis page is not the whole chain"
        );
        assert_eq!(w.balance().darks(), 2 * reward);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn address_string_roundtrips() {
        let d = tmpdir("addr");
        let w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let decoded = Address::decode(&w.address_string()).unwrap();
        assert_eq!(decoded, w.address());
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn scanning_finds_a_coinbase_and_reports_balance() {
        let d = tmpdir("scan");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;

        let cb = build_coinbase(&w.address(), reward, 0, ctx).unwrap();
        let body = BlockBody::aggregate(&[cb]);
        let mut ledger = LedgerState::genesis();
        ledger.apply_block(&body, Height(0), reward, ctx).unwrap();

        let block = Block {
            header: nightfall_consensus::BlockHeader {
                version: nightfall_types::PROTOCOL_VERSION,
                height: Height(0),
                prev_hash: nightfall_types::Hash256::ZERO,
                utxo_root: ledger.utxo_root(),
                kernel_sum: ledger.kernel_sum(),
                body_root: body.hash(),
                timestamp_unix: 1,
                difficulty: 1,
                nonce: 0,
                reward_darks: reward,
            },
            body,
        };

        assert_eq!(w.scan_blocks(std::slice::from_ref(&block)).unwrap(), 1);
        assert_eq!(w.balance().darks(), reward);

        // Rescanning must not double-count.
        assert_eq!(w.scan_blocks(&[block]).unwrap(), 0);
        assert_eq!(w.balance().darks(), reward);

        fs::remove_dir_all(&d).ok();
    }

    /// A restored backup must not put old payments back on the wire.
    ///
    /// Every sync hands unconfirmed sends to the node again, which is right
    /// for payments this wallet actually made and wrong for payments read out
    /// of a backup file: that file is a photograph, and the chain has moved
    /// since. Quarantine withholds the automatic re-send without freezing the
    /// entry — and it applies to the imported payments only.
    #[test]
    fn an_imported_pending_send_is_never_resent_on_its_own() {
        let d = tmpdir("quarantine");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;

        // Two mined coins, because a payment consumes its input whole and the
        // change only comes back when the block carrying it is scanned. The
        // second payment at the end of this test needs a coin of its own.
        let blocks: Vec<Block> = (0..2u64)
            .map(|height| {
                let cb = build_coinbase(&w.address(), reward, height, ctx).unwrap();
                let body = BlockBody::aggregate(&[cb]);
                let mut ledger = LedgerState::genesis();
                ledger
                    .apply_block(&body, Height(height), reward, ctx)
                    .unwrap();
                Block {
                    header: nightfall_consensus::BlockHeader {
                        version: nightfall_types::PROTOCOL_VERSION,
                        height: Height(height),
                        prev_hash: nightfall_types::Hash256::ZERO,
                        utxo_root: ledger.utxo_root(),
                        kernel_sum: ledger.kernel_sum(),
                        body_root: body.hash(),
                        timestamp_unix: 1 + height,
                        difficulty: 1,
                        nonce: height,
                        reward_darks: reward,
                    },
                    body,
                }
            })
            .collect();
        assert_eq!(w.scan_blocks(&blocks).unwrap(), 2, "two coins to spend");

        let other = WalletKeys::generate().address();
        let tx = w.create_payment(&other, 1_000, 10, "").unwrap();
        w.record_send(&tx, 1_000, String::new()).unwrap();

        // Baseline: an ordinary pending send is offered for re-sending.
        assert_eq!(w.resendable().len(), 1, "the fixture must be resendable");

        assert_eq!(w.quarantine_pending_sends().unwrap(), 1);
        assert!(
            w.resendable().is_empty(),
            "an imported payment must not be handed to a node"
        );
        assert_eq!(w.quarantined().len(), 1, "and it must be visible instead");

        // Marking twice must not double-count what is waiting for the owner.
        assert_eq!(w.quarantine_pending_sends().unwrap(), 0);

        // The mark has to survive a restart, or the next sync resends anyway.
        drop(w);
        let mut reopened = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        assert!(
            reopened.resendable().is_empty(),
            "quarantine must be persisted, not just in memory"
        );
        assert_eq!(reopened.quarantined().len(), 1);

        // And it is per payment, not a switch that disables re-sending: a
        // payment made after the import behaves normally.
        let fresh = reopened.create_payment(&other, 2_000, 10, "").unwrap();
        reopened.record_send(&fresh, 2_000, String::new()).unwrap();
        let live = reopened.resendable();
        assert_eq!(live.len(), 1, "a new payment must still be resendable");
        assert_eq!(live[0].0, fresh.txid().to_hex());

        fs::remove_dir_all(&d).ok();
    }

    // Scanner fixtures, not consensus-validation fixtures: public deterministic
    // keys and genuine signed payments, no node, file, peer or real funds.
    fn pending_scan_fixture() -> (Wallet, Vec<Block>, Transaction) {
        let mut wallet = Wallet::in_memory(NetworkId::Devnet, WalletKeys::from_seed([0; 32]), 0);
        let other = WalletKeys::from_seed([1; 32]).address();
        let context = NetworkId::Devnet.proof_context();
        let mut blocks: Vec<Block> = Vec::new();
        for (height, address) in [wallet.address(), other].iter().enumerate() {
            let reward = 20 * DARKS_PER_NIGHT;
            let coinbase = build_coinbase(address, reward, height as u64, context).unwrap();
            let body = BlockBody::aggregate(&[coinbase]);
            let ledger = LedgerState::genesis();
            blocks.push(Block {
                header: nightfall_consensus::BlockHeader {
                    version: nightfall_types::PROTOCOL_VERSION,
                    height: Height(height as u64),
                    prev_hash: blocks.last().map(Block::hash).unwrap_or_default(),
                    body_root: body.hash(),
                    utxo_root: ledger.utxo_root(),
                    kernel_sum: ledger.kernel_sum(),
                    timestamp_unix: 1_800_000_000 + height as u64,
                    difficulty: 1,
                    nonce: height as u64,
                    reward_darks: reward,
                },
                body,
            });
        }
        wallet.scan_blocks(&blocks).unwrap();
        let tx = wallet
            .create_payment(&other, 1_000, 10, "public fixture")
            .unwrap();
        wallet
            .record_send(&tx, 1_000, "public fixture".into())
            .unwrap();
        (wallet, blocks, tx)
    }

    fn light_outputs(blocks: &[Block]) -> Vec<LightOutput> {
        blocks
            .iter()
            .flat_map(|block| {
                block.body.outputs.iter().map(|output| LightOutput {
                    height: block.header.height.0,
                    timestamp: block.header.timestamp_unix,
                    commit: hex::encode(output.commit.0),
                    ephemeral_pk: hex::encode(output.ephemeral_pk),
                    output_pk: hex::encode(output.output_pk),
                    view_tag: output.view_tag,
                    payload: hex::encode(&output.payload),
                    coinbase: output.features.is_coinbase(),
                })
            })
            .collect()
    }

    #[test]
    fn anchored_light_scan_validates_the_whole_page_before_advancing() {
        let (source, blocks, _) = pending_scan_fixture();
        let mut wallet =
            Wallet::in_memory(source.network, WalletKeys::from_seed(source.keys.seed), 0);
        let outputs = light_outputs(&blocks);
        let first = blocks[0].hash().to_hex();
        let last = blocks[1].hash().to_hex();
        let before = wallet.export_state().unwrap();
        for kind in 0..6 {
            let mut invalid = outputs.clone();
            match kind {
                0 => invalid[0].commit = "bad".into(),
                1 => invalid[0].height = 2,
                2 => invalid[0].payload = "zz".into(),
                3 => invalid[0].ephemeral_pk = "ff".repeat(32),
                4 => invalid.push(invalid[0].clone()),
                _ => invalid[0].output_pk = "bad".into(),
            }
            assert!(wallet
                .ingest_anchored_scan_page(&invalid, &[], 0, 1, &first, &last)
                .is_err());
            assert_eq!(wallet.export_state().unwrap(), before);
        }
        assert!(wallet
            .ingest_anchored_scan_page(&outputs, &["bad".into()], 0, 1, &first, &last)
            .is_err());
        assert_eq!(wallet.export_state().unwrap(), before);
        // A valid foreign output of another payload length (up to 256 bytes
        // from the 2.0 upgrade) is just not ours; it must not stop the scan.
        {
            let mut probe =
                Wallet::in_memory(source.network, WalletKeys::from_seed(source.keys.seed), 0);
            let mut mixed = outputs.clone();
            let foreign = WalletKeys::generate();
            let (other, _) =
                nightfall_crypto::create_output(&foreign.address(), 5, "", b"nightfall:test")
                    .unwrap();
            let mut extra = mixed[0].clone();
            extra.commit = hex::encode(other.commit.0);
            extra.ephemeral_pk = hex::encode(other.ephemeral_pk);
            extra.output_pk = hex::encode(other.output_pk);
            extra.coinbase = false;
            extra.payload = "ab".repeat(200);
            mixed.push(extra);
            assert_eq!(
                probe
                    .ingest_anchored_scan_page(&mixed, &[], 0, 1, &first, &last)
                    .unwrap(),
                1
            );
        }
        assert_eq!(
            wallet
                .ingest_anchored_scan_page(&outputs, &[], 0, 1, &first, &last)
                .unwrap(),
            1
        );
        assert_eq!(wallet.scan_anchor(), last);
        assert_eq!(wallet.scanned_to(), 1);
        let saved = wallet.export_state().unwrap();
        assert!(wallet
            .ingest_anchored_scan_page(&[], &[], 1, 1, &first, &first)
            .is_err());
        assert!(wallet
            .ingest_anchored_scan_page(&[], &[], 2, 2, &last, &last)
            .is_err());
        assert!(wallet
            .ingest_anchored_scan_page(&[], &[], 1, 1, &last, &first)
            .is_err());
        assert_eq!(wallet.export_state().unwrap(), saved);
        assert_eq!(
            wallet
                .ingest_anchored_scan_page(&light_outputs(&blocks[1..]), &[], 1, 1, &last, &last)
                .unwrap(),
            0
        );
        assert_eq!(wallet.export_state().unwrap(), saved);
    }

    #[test]
    fn light_rebuild_preserves_invoices_and_withholds_every_saved_send() {
        let (mut wallet, blocks, tx) = pending_scan_fixture();
        let invoice = counter::Invoice {
            reference: "public-invoice".into(),
            amount_darks: Some(123),
            description: "retained during recovery".into(),
            created_unix: 1,
            expires_unix: None,
            closed_note: Some("settled in cash".into()),
        };
        wallet.add_invoice(invoice.clone()).unwrap();
        // A snapshot predating anchors must not silently adopt today's hash.
        wallet.db.scanned_tip.clear();
        assert!(wallet.needs_light_rebuild());
        let first = blocks[0].hash().to_hex();
        let last = blocks[1].hash().to_hex();
        let before = wallet.export_state().unwrap();
        assert!(wallet
            .ingest_anchored_scan_page(&[], &[], 1, 1, &last, &last)
            .is_err());
        assert_eq!(wallet.export_state().unwrap(), before);
        // Even a previously confirmed payment must be quarantined by rebuild.
        wallet
            .db
            .history
            .iter_mut()
            .find(|entry| entry.direction == Direction::Sent)
            .unwrap()
            .height = Some(1);
        wallet.begin_light_rescan().unwrap();
        assert!(!wallet.needs_light_rebuild());
        assert_eq!(wallet.invoices(), &[invoice]);
        assert_eq!(wallet.history().len(), 1);
        assert!(wallet.history()[0].is_pending() && wallet.history()[0].quarantined);
        assert_eq!(
            wallet.history()[0].raw.as_deref(),
            Some(serde_json::to_string(&tx).unwrap().as_str())
        );
        let mut reopened = Wallet::import_state(&wallet.export_state().unwrap()).unwrap();
        reopened
            .ingest_anchored_scan_page(&light_outputs(&blocks), &[], 0, 1, &first, &last)
            .unwrap();
        assert!(reopened.resendable().is_empty());
        assert!(
            reopened.select_coins_at(1, 2000, 1440).is_err(),
            "rebuild must not release signed inputs"
        );
        reopened
            .reserve_commits(&[tx.inputs[0].commit.to_hex()])
            .unwrap();
        let reserved = reopened.export_state().unwrap();
        assert!(reopened.begin_light_rescan().is_err());
        assert_eq!(reopened.export_state().unwrap(), reserved);
        reopened
            .release_commits(&[tx.inputs[0].commit.to_hex()])
            .unwrap();
        reopened
            .put_swap_checkpoint("00000000-0000-4000-8000-000000000001", 0, "public fixture")
            .unwrap();
        let journal = reopened.export_state().unwrap();
        assert!(reopened.begin_light_rescan().is_err());
        assert_eq!(reopened.export_state().unwrap(), journal);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_wallet_folder_and_its_database_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("nf-private-{}-{}", std::process::id(), unix_secs()));
        let dir = root.join("wallet");
        let w = Wallet::open(&dir, NetworkId::Devnet, "test.seed").unwrap();
        w.save().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&w.db_path), 0o600);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn air_answer_is_durable_idempotent_and_bound_to_the_entire_intent() {
        let (mut wallet, _, _) = pending_scan_fixture();
        // Start with the public fixture coin available for the Air request.
        wallet.db.history.clear();
        wallet.db.outputs[0].spent = false;
        // A repeated request must succeed from its saved answer even if all
        // available coins are reserved, so no invented coin is needed.
        let intent = air::Intent {
            network: NetworkId::Devnet,
            to: WalletKeys::from_seed([1; 32]).address(),
            amount_darks: 1000,
            fee_darks: nightfall_types::DARKS_PER_NIGHT / 1_000,
            tip_height: 2000,
            nonce: "12".repeat(32),
            expires_unix: 5000,
        };
        // Below the relay floor: refused before anything is reserved.
        let untouched = wallet.export_state().unwrap();
        let cheap = air::Intent {
            fee_darks: 10,
            nonce: "34".repeat(32),
            ..intent.clone()
        };
        assert!(wallet.prepare_air_payment(&cheap, 10, 99).is_err());
        assert_eq!(wallet.export_state().unwrap(), untouched);
        let signed = wallet.prepare_air_payment(&intent, 10, 100).unwrap();
        let mut reopened = Wallet::import_state(&wallet.export_state().unwrap()).unwrap();
        let retry = reopened.prepare_air_payment(&intent, 10, 101).unwrap();
        assert_eq!(
            serde_json::to_string(&signed).unwrap(),
            serde_json::to_string(&retry).unwrap()
        );
        assert_eq!(
            reopened
                .history()
                .iter()
                .filter(|entry| entry.direction == Direction::Sent)
                .count(),
            1
        );
        let before = reopened.export_state().unwrap();
        let mut changed = intent.clone();
        changed.amount_darks += 1;
        assert!(reopened.prepare_air_payment(&changed, 10, 102).is_err());
        assert!(reopened.prepare_air_payment(&intent, 10, 5001).is_err());
        assert_eq!(reopened.export_state().unwrap(), before);
        let invoice = counter::Invoice {
            reference: "kept".into(),
            amount_darks: None,
            description: "public invoice".into(),
            created_unix: 1,
            expires_unix: None,
            closed_note: None,
        };
        reopened.add_invoice(invoice.clone()).unwrap();
        // Low-level reset is also used by recovery tools; it must keep both
        // local invoices and the nonce journal, which the chain cannot recover.
        reopened.reset_scan().unwrap();
        assert_eq!(reopened.invoices(), &[invoice]);
        assert_eq!(
            reopened
                .prepare_air_payment(&intent, 10, 103)
                .unwrap()
                .txid(),
            signed.txid()
        );
    }

    #[test]
    fn automatically_reconciled_payments_are_not_revived_on_the_wire() {
        let (mut wallet, blocks, tx) = pending_scan_fixture();
        wallet
            .db
            .history
            .iter_mut()
            .find(|entry| entry.direction == Direction::Sent)
            .unwrap()
            .height = Some(1);
        wallet.scan_blocks(&blocks).unwrap();
        let send = wallet
            .history()
            .iter()
            .find(|entry| entry.txid == tx.txid().to_hex())
            .unwrap();
        assert!(send.is_pending() && send.quarantined);
        assert!(wallet.resendable().is_empty());
        assert!(wallet.select_coins_at(1, 2000, 10).is_err());
    }

    #[test]
    fn imported_confirmed_sends_stay_quarantined_after_a_reorg() {
        let (mut wallet, canonical, tx) = pending_scan_fixture();
        let mut confirmed = canonical.clone();
        let coinbase = build_coinbase(
            &WalletKeys::from_seed([1; 32]).address(),
            20 * DARKS_PER_NIGHT,
            1,
            NetworkId::Devnet.proof_context(),
        )
        .unwrap();
        confirmed[1].body = BlockBody::aggregate(&[coinbase, tx.clone()]);
        confirmed[1].header.body_root = confirmed[1].body.hash();
        wallet.scan_blocks(&confirmed).unwrap();
        assert!(wallet.unconfirmed_sends().is_empty());
        assert_eq!(wallet.quarantine_imported_sends().unwrap(), 0);
        let sent = wallet
            .history()
            .iter()
            .find(|e| e.direction == Direction::Sent)
            .unwrap();
        assert!(sent.height.is_some() && sent.quarantined);

        let password = "public reorg backup password";
        let sealed = crate::vault::Vault::create(&wallet, password).unwrap();
        let mut reopened = crate::vault::Vault::from_bytes(sealed.sealed_bytes()).unwrap();
        reopened.unlock(password, NetworkId::Devnet).unwrap();
        let restored = reopened.wallet_mut().unwrap();
        restored.scan_blocks(&canonical).unwrap();
        assert_eq!(restored.unconfirmed_sends().len(), 1);
        assert_eq!(restored.quarantined().len(), 1);
        assert!(
            restored.resendable().is_empty(),
            "a reorg is not authorization to send"
        );
        reopened.lock().unwrap();
        reopened.unlock(password, NetworkId::Devnet).unwrap();
        assert!(reopened.wallet().unwrap().resendable().is_empty());
        assert_eq!(reopened.wallet().unwrap().quarantined().len(), 1);
    }

    #[test]
    fn canonical_scans_do_not_release_unresolved_payment_inputs() {
        for imported in [false, true] {
            let (mut wallet, canonical, tx) = pending_scan_fixture();
            if imported {
                assert_eq!(wallet.quarantine_imported_sends().unwrap(), 1);
            }
            // The chain does not contain this payment, but its signed raw
            // transaction still exists and may still arrive at a miner.
            wallet.scan_blocks(&canonical).unwrap();
            let commitment = tx.inputs[0].commit;
            assert!(
                !wallet
                    .outputs()
                    .iter()
                    .find(|o| o.commit == commitment)
                    .unwrap()
                    .spent
            );
            let assert_held = |wallet: &Wallet| {
                assert_eq!(wallet.balance().darks(), 0);
                assert_eq!(wallet.balances(100, 10).available, 0);
                assert_eq!(wallet.balances(100, 10).pending_out, 1_010);
                assert_eq!(wallet.spendable_count(), 0);
                assert!(wallet.spendable_outputs(100, 10).is_empty());
                assert!(wallet.select_coins_at(1, 100, 10).is_err());
                assert!(wallet.pick_commit_hexes_at(1, 100, 10).is_err());
                assert!(wallet
                    .create_payment_from_commits_at(
                        &[commitment.to_hex()],
                        &WalletKeys::from_seed([1; 32]).address(),
                        1,
                        10,
                        "conflicting payment",
                        100,
                        10,
                    )
                    .is_err());
                assert_eq!(wallet.resendable().len(), usize::from(!imported));
            };
            assert_held(&wallet);
            let password = "public pending input password";
            let sealed = crate::vault::Vault::create(&wallet, password).unwrap();
            let mut reopened = crate::vault::Vault::from_bytes(sealed.sealed_bytes()).unwrap();
            reopened.unlock(password, NetworkId::Devnet).unwrap();
            assert_held(reopened.wallet().unwrap());
        }
    }

    #[test]
    fn state_import_refuses_unknown_nested_safety_fields_but_keeps_legacy_defaults() {
        let (wallet, _, _) = pending_scan_fixture();
        let state: serde_json::Value =
            serde_json::from_str(&wallet.export_state().unwrap()).unwrap();
        for pointer in ["/db", "/db/history/0", "/db/outputs/0"] {
            let mut future = state.clone();
            future
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("future_safety_hold".into(), true.into());
            assert!(
                Wallet::import_state(&future.to_string()).is_err(),
                "unknown field at {pointer}"
            );
        }
        let mut legacy = state;
        let db = legacy["db"].as_object_mut().unwrap();
        for field in ["birth_height", "reserved", "scanned_tip"] {
            db.remove(field);
        }
        for entry in db["history"].as_array_mut().unwrap() {
            for field in ["spent_commits", "raw", "quarantined"] {
                entry.as_object_mut().unwrap().remove(field);
            }
        }
        for output in db["outputs"].as_array_mut().unwrap() {
            output.as_object_mut().unwrap().remove("is_coinbase");
        }
        let restored = Wallet::import_state(&legacy.to_string()).unwrap();
        assert_eq!(restored.address(), wallet.address());
        assert_eq!(restored.db.birth_height, 0);
        assert!(restored.db.reserved.is_empty() && restored.db.scanned_tip.is_empty());
        assert!(restored
            .history()
            .iter()
            .all(|entry| !entry.quarantined && entry.raw.is_none()));
    }

    #[test]
    fn spending_more_than_the_balance_fails_clearly() {
        let d = tmpdir("insufficient");
        let w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let other = WalletKeys::generate().address();
        let e = w.create_payment(&other, 1_000, 10, "").unwrap_err();
        assert!(e.to_string().contains("insufficient funds"), "got: {e}");
        fs::remove_dir_all(&d).ok();
    }

    /// The till survives a restart, and refuses the one thing that would make
    /// its matching ambiguous.
    #[test]
    fn invoices_persist_and_a_reference_is_never_reused() {
        use crate::counter::{Invoice, InvoiceState};

        let d = tmpdir("till");
        let invoice = |reference: &str| Invoice {
            reference: reference.into(),
            amount_darks: Some(500),
            description: "two coffees".into(),
            created_unix: 1_000,
            expires_unix: Some(2_000),
            closed_note: None,
        };

        {
            let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
            w.add_invoice(invoice("  A-17  ")).unwrap();
            // Trimmed on the way in, so the stored reference is the one a memo
            // will be compared against.
            assert_eq!(w.invoices()[0].reference, "A-17");

            let again = w.add_invoice(invoice("A-17")).unwrap_err().to_string();
            assert!(again.contains("already has an invoice"), "{again}");
            assert!(again.contains("same payment"), "{again}");
            assert_eq!(
                w.invoices().len(),
                1,
                "a refused invoice must not be stored"
            );

            let empty = w.add_invoice(invoice("   ")).unwrap_err().to_string();
            assert!(empty.contains("reference"), "{empty}");

            w.add_invoice(invoice("B-18")).unwrap();
            assert!(
                w.close_invoice("B-18", "  ").is_err(),
                "a closure needs a reason"
            );
            w.close_invoice("B-18", "paid in cash").unwrap();
        }

        // A new process, reading the file back.
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        assert_eq!(w.invoices().len(), 2);
        let till = w.till(1_500);
        assert_eq!(till[0].1.state, InvoiceState::Open);
        assert_eq!(till[1].1.state, InvoiceState::Closed);
        assert_eq!(
            till[1].1.received_darks, 0,
            "closing by hand must not invent money"
        );

        assert!(w.remove_invoice("nope").is_err());
        w.remove_invoice("A-17").unwrap();
        assert_eq!(w.invoices().len(), 1);

        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn reserved_output_is_not_spent_as_a_normal_payment() {
        let d = tmpdir("reserved");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let commit = Commitment::from_point(nightfall_crypto::generator_g());
        w.test_insert_output(OwnedOutput {
            commit,
            value: 1_000_000,
            blind_hex: hex::encode([1u8; 32]),
            key_offset_hex: hex::encode([2u8; 32]),
            memo: String::new(),
            height: 0,
            spent: false,
            is_coinbase: false,
        });
        w.reserve_commits(&[commit.to_hex()]).unwrap();
        let other = WalletKeys::generate().address();
        let e = w.create_payment(&other, 1, 1, "").unwrap_err();
        assert!(
            e.to_string().contains("insufficient funds"),
            "reserved coin was selectable; got {e}"
        );
        w.release_commits(&[commit.to_hex()]).unwrap();
        // After release the selector sees the coin. Building the tx still
        // needs a real spend secret; we only assert selection succeeds.
        assert!(w.select_coins(1).is_ok());
        let picked = w.pick_commit_hexes_at(1, 0, 0).unwrap();
        assert_eq!(picked, vec![commit.to_hex()]);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn bounded_selection_preserves_wallet_filters_and_ties() {
        let keys = WalletKeys::from_seed([7u8; 32]);
        let mut wallet = Wallet::in_memory(NetworkId::Devnet, keys, 0);
        let mut commits = Vec::new();

        for (i, value) in [7u64, 9, 9, 100, 200, 300, 6].into_iter().enumerate() {
            let blind = Scalar::from(i as u64 + 1);
            let commit = Commitment::new(value, &blind);
            commits.push(commit.to_hex());

            wallet.test_insert_output(OwnedOutput {
                commit,
                value,
                blind_hex: hex::encode(blind.to_bytes()),
                key_offset_hex: hex::encode(Scalar::ZERO.to_bytes()),
                memo: String::new(),
                height: 9,
                spent: i == 3,
                is_coinbase: i == 4,
            });
        }

        wallet.reserve_commits(&[commits[5].clone()]).unwrap();

        assert_eq!(
            wallet.pick_commit_hexes_at(10, 10, 5).unwrap(),
            vec![commits[1].clone(), commits[2].clone()]
        );

        assert!(wallet.pick_commit_hexes_at(0, 10, 5).unwrap().is_empty());

        assert!(wallet
            .pick_commit_hexes_at(32, 10, 5)
            .unwrap_err()
            .to_string()
            .contains("insufficient funds"));

        assert_eq!(
            wallet.pick_commit_hexes_at(31, 10, 5).unwrap(),
            vec![
                commits[1].clone(),
                commits[2].clone(),
                commits[0].clone(),
                commits[6].clone()
            ]
        );

        assert_eq!(
            wallet.pick_commit_hexes_at(10, 14, 5).unwrap(),
            vec![commits[4].clone()]
        );
    }

    #[test]
    fn coin_selection_refuses_fragmented_balance_over_consensus_input_limit() {
        let keys = WalletKeys::from_seed([7u8; 32]);
        let mut wallet = Wallet::in_memory(NetworkId::Devnet, keys, 0);

        for i in 0..=MAX_INPUTS {
            let blind = Scalar::from((i as u64) + 1);
            wallet.test_insert_output(OwnedOutput {
                commit: Commitment::new(1, &blind),
                value: 1,
                blind_hex: hex::encode(blind.to_bytes()),
                key_offset_hex: hex::encode(Scalar::ZERO.to_bytes()),
                memo: String::new(),
                height: 0,
                spent: false,
                is_coinbase: false,
            });
        }

        let at_limit = wallet
            .select_coins(MAX_INPUTS as u64)
            .expect("exactly MAX_INPUTS inputs must remain selectable");
        assert_eq!(at_limit.len(), MAX_INPUTS);

        let err = wallet
            .select_coins(MAX_INPUTS as u64 + 1)
            .expect_err("MAX_INPUTS + 1 fragmented inputs must be rejected");
        let message = err.to_string();
        let limit_message = format!("more than {} coins", MAX_INPUTS);

        assert!(
            message.contains(&limit_message),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("spread over many small outputs"),
            "fragmentation must be explicit: {message}"
        );
    }

    #[test]
    fn a_reserved_coin_can_still_fund_the_swap_lock() {
        let d = tmpdir("reserved-lock");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;
        let cb = build_coinbase(&w.address(), reward, 0, ctx).unwrap();
        let body = BlockBody::aggregate(&[cb]);
        let mut ledger = LedgerState::genesis();
        ledger.apply_block(&body, Height(0), reward, ctx).unwrap();
        let block = Block {
            header: nightfall_consensus::BlockHeader {
                version: nightfall_types::PROTOCOL_VERSION,
                height: Height(0),
                prev_hash: nightfall_types::Hash256::ZERO,
                utxo_root: ledger.utxo_root(),
                kernel_sum: ledger.kernel_sum(),
                body_root: body.hash(),
                timestamp_unix: 1,
                difficulty: 1,
                nonce: 0,
                reward_darks: reward,
            },
            body,
        };
        assert_eq!(w.scan_blocks(std::slice::from_ref(&block)).unwrap(), 1);
        let commit = w.outputs()[0].commit.to_hex();
        w.reserve_commits(std::slice::from_ref(&commit)).unwrap();
        let e = w.create_payment(&w.address(), 1, 1, "").unwrap_err();
        assert!(
            e.to_string().contains("insufficient funds"),
            "ordinary spend must not take the reserved coin: {e}"
        );
        let to = WalletKeys::generate().address();
        let fee = DARKS_PER_NIGHT / 1_000;
        let amount = reward - fee;
        let tx = w
            .create_payment_from_commits_at(
                std::slice::from_ref(&commit),
                &to,
                amount,
                fee,
                "swap-lock",
                20,
                10,
            )
            .expect("reserved coin must still fund the lock");
        assert!(tx.inputs.iter().any(|i| i.commit.to_hex() == commit));
        fs::remove_dir_all(&d).ok();
    }

    /// Issue #64: a long-running miner's own state outgrows the bound on
    /// external imports, and Core's background scan copies the wallet through
    /// export/import. The copy must keep working at any size, while outside
    /// input stays bounded.
    #[test]
    fn own_state_larger_than_the_old_16_mib_bound_still_copies() {
        let keys = WalletKeys::from_seed([9u8; 32]);
        let mut wallet = Wallet::in_memory(NetworkId::Devnet, keys, 0);
        let mut i: u64 = 0;
        while wallet.export_state().unwrap().len() <= 16 * 1024 * 1024 {
            for _ in 0..4_000 {
                i += 1;
                let blind = Scalar::from(i);
                wallet.test_insert_output(OwnedOutput {
                    commit: Commitment::new(600_000_000, &blind),
                    value: 600_000_000,
                    blind_hex: hex::encode(blind.to_bytes()),
                    key_offset_hex: hex::encode(Scalar::from(i + 7).to_bytes()),
                    memo: String::new(),
                    height: i,
                    spent: false,
                    is_coinbase: true,
                });
            }
        }
        let blob = wallet.export_state().unwrap();
        assert!(blob.len() > 16 * 1024 * 1024);
        let copy = Wallet::import_own_state(&blob).expect("own state copies at any size");
        assert_eq!(copy.export_state().unwrap(), blob);
        assert_eq!(copy.address_string(), wallet.address_string());
        // Within the raised external bound, the outside path accepts it too.
        assert!(blob.len() <= vault::MAX_PLAINTEXT_BYTES);
        assert!(Wallet::import_state(&blob).is_ok());
    }

    #[test]
    fn external_state_over_the_bound_is_refused_before_parsing() {
        let blob = " ".repeat(vault::MAX_PLAINTEXT_BYTES + 1);
        let err = Wallet::import_state(&blob)
            .err()
            .expect("oversized input must be refused");
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn in_memory_export_import_roundtrips() {
        let keys = WalletKeys::generate();
        let phrase = keys.to_mnemonic();
        let w = Wallet::in_memory(NetworkId::Devnet, keys, 7);
        let blob = w.export_state().unwrap();
        assert!(
            !blob.contains(&phrase),
            "mnemonic must not leak into the export blob"
        );
        let w2 = Wallet::import_state(&blob).unwrap();
        assert_eq!(w.address_string(), w2.address_string());
        assert_eq!(w.scan_from(), 7);
        assert_eq!(w2.scan_from(), 7);
        let restored = WalletKeys::from_mnemonic(&phrase).unwrap();
        assert_eq!(restored.address(), w.address());
    }

    #[test]
    fn failed_swap_reservation_edits_preserve_memory_and_disk() {
        let dir = tmpdir("reservation-rollback");
        let mut wallet = Wallet::open(&dir, NetworkId::Devnet, "w.seed").unwrap();
        let first = vec!["11".repeat(32)];
        wallet.reserve_commits(&first).unwrap();
        let before = wallet.export_state().unwrap();
        let disk = fs::read(&wallet.db_path).unwrap();
        let temporary = wallet.db_path.with_extension("json.tmp");
        fs::create_dir(&temporary).unwrap();
        assert!(wallet.release_commits(&first).is_err());
        assert_eq!(wallet.export_state().unwrap(), before);
        assert!(wallet.reserve_commits(&["22".repeat(32)]).is_err());
        assert_eq!(wallet.export_state().unwrap(), before);
        assert_eq!(fs::read(&wallet.db_path).unwrap(), disk);
        fs::remove_dir(&temporary).unwrap();
        wallet.release_commits(&first).unwrap();
        assert!(!wallet.has_reservations());
        drop(wallet);
        fs::remove_dir_all(dir).unwrap();
    }

    fn branch_block(owner: &Address, height: u64, nonce: u64) -> Block {
        let ctx = NetworkId::Devnet.proof_context();
        let reward = 20 * DARKS_PER_NIGHT;
        let cb = build_coinbase(owner, reward, height, ctx).unwrap();
        let body = BlockBody::aggregate(&[cb]);
        let mut ledger = LedgerState::genesis();
        ledger
            .apply_block(&body, Height(height), reward, ctx)
            .unwrap();
        Block {
            header: nightfall_consensus::BlockHeader {
                version: nightfall_types::PROTOCOL_VERSION,
                height: Height(height),
                prev_hash: nightfall_types::Hash256::ZERO,
                body_root: body.hash(),
                utxo_root: ledger.utxo_root(),
                kernel_sum: ledger.kernel_sum(),
                timestamp_unix: 1_800_000_000 + height,
                difficulty: 1,
                nonce,
                reward_darks: reward,
            },
            body,
        }
    }

    /// The community report behind 1.0.6: a node resynced off a dead branch
    /// whose tip was *taller* than the network's chain. Every scan asked for
    /// a height the wallet had "already" seen, and the wallet waited for ever.
    /// Rebasing on the whole shorter chain must drop the branch's coins, move
    /// the scan position down, and anchor it on the network's chain.
    #[test]
    fn a_wallet_rebases_onto_a_shorter_chain_after_a_dead_branch() {
        let d = tmpdir("rebase-shorter");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let me = w.address();
        let stranger = WalletKeys::generate().address();
        let reward = 20 * DARKS_PER_NIGHT;

        let dead: Vec<Block> = (0..=5).map(|h| branch_block(&me, h, h)).collect();
        w.scan_blocks(&dead).unwrap();
        assert_eq!(w.outputs().len(), 6);
        assert_eq!(w.scanned_to(), 5);

        // The network's chain shares block 0 and is three blocks shorter.
        let mut net = vec![dead[0].clone()];
        net.extend((1..=3).map(|h| branch_block(&stranger, h, 100 + h)));
        // An ordinary page from the overlap is refused or meaningless here;
        // the rebase is the path.
        w.rebase_on_shorter_chain(&net).unwrap();
        assert_eq!(
            w.outputs().len(),
            1,
            "coins mined on the dead branch must go"
        );
        assert_eq!(w.balance().darks(), reward);
        assert_eq!(w.scanned_to(), 3);
        assert_eq!(w.scan_anchor(), net[3].hash().to_hex());

        // Ordinary paging continues from the new anchor.
        let next = vec![net[3].clone(), branch_block(&me, 4, 104)];
        w.scan_blocks(&next).unwrap();
        assert_eq!(w.scanned_to(), 4);
        assert_eq!(w.balance().darks(), 2 * reward);

        // A chain that is not shorter is not a rebase.
        let mut taller = net.clone();
        taller.push(next[1].clone());
        taller.push(branch_block(&stranger, 5, 105));
        assert!(w.rebase_on_shorter_chain(&taller).is_err());
        // Nor is a range that does not start at the birth height.
        assert!(w.rebase_on_shorter_chain(&net[1..]).is_err());
        fs::remove_dir_all(&d).ok();
    }

    /// Releasing a send that can never confirm returns its surviving inputs,
    /// except one still claimed by another pending send.
    #[test]
    fn releasing_an_impossible_send_returns_only_unclaimed_inputs() {
        let d = tmpdir("release-sends");
        let mut w = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        let me = w.address();
        let blocks: Vec<Block> = (0..=2).map(|h| branch_block(&me, h, h)).collect();
        w.scan_blocks(&blocks).unwrap();
        let c: Vec<[u8; 32]> = w.outputs().iter().map(|o| o.commit.0).collect();
        let pending = |txid: &str, inputs: Vec<[u8; 32]>| HistoryEntry {
            direction: Direction::Sent,
            amount: 1,
            fee: 1,
            memo: String::new(),
            height: None,
            txid: txid.into(),
            timestamp: 0,
            spent_commits: inputs,
            raw: None,
            quarantined: false,
            failed: false,
        };
        w.db.history.push(pending("dead", vec![c[0], c[1]]));
        w.db.history.push(pending("other", vec![c[1]]));
        for o in w.db.outputs.iter_mut() {
            if o.commit.0 == c[0] || o.commit.0 == c[1] {
                o.spent = true;
            }
        }
        let unspend: BTreeSet<[u8; 32]> = [c[0], c[1]].into_iter().collect();
        // Inject a write failure before the atomic rename. Neither history nor
        // input availability may change on error, including after reopening.
        w.save().unwrap();
        let before = w.export_state().unwrap();
        let disk = fs::read(&w.db_path).unwrap();
        let temporary = w.db_path.with_extension("json.tmp");
        fs::create_dir(&temporary).unwrap();
        assert!(w.release_sends(&["dead".to_string()], &unspend).is_err());
        assert_eq!(w.export_state().unwrap(), before);
        assert_eq!(fs::read(&w.db_path).unwrap(), disk);
        fs::remove_dir(&temporary).unwrap();
        assert_eq!(w.release_sends(&["dead".to_string()], &unspend).unwrap(), 1);
        assert!(w
            .history()
            .iter()
            .any(|e| e.txid == "dead" && e.failed && !e.is_pending()));
        assert!(!w.resendable().iter().any(|(txid, _)| txid == "dead"));
        assert!(w.history().iter().any(|e| e.txid == "other"));
        let spent = |commit: [u8; 32]| {
            w.outputs()
                .iter()
                .find(|o| o.commit.0 == commit)
                .unwrap()
                .spent
        };
        assert!(
            !spent(c[0]),
            "an input only the released send held must return"
        );
        assert!(
            spent(c[1]),
            "an input another pending send still claims stays reserved"
        );
        let reopened = Wallet::open(&d, NetworkId::Devnet, "w.seed").unwrap();
        assert!(reopened
            .history()
            .iter()
            .any(|e| e.txid == "dead" && e.failed));
        assert!(!reopened.pending_input_commits().contains(&c[0]));
        assert!(reopened.pending_input_commits().contains(&c[1]));
        // Old snapshots without the new flag remain readable and pending.
        let mut old = serde_json::to_value(pending("old", vec![c[2]])).unwrap();
        old.as_object_mut().unwrap().remove("failed");
        assert!(serde_json::from_value::<HistoryEntry>(old)
            .unwrap()
            .is_pending());
        // Releasing an unknown or already-released send changes nothing.
        assert_eq!(w.release_sends(&["dead".to_string()], &unspend).unwrap(), 0);
        fs::remove_dir_all(&d).ok();
    }
}

#[cfg(test)]
mod authenticated_checkpoint_scan_tests {
    use super::*;

    fn fixture() -> (Wallet, LightOutput) {
        let keys = WalletKeys::generate();

        let (out, _) = nightfall_crypto::create_output(
            &keys.address(),
            27_000_000,
            "checkpoint-scan",
            NetworkId::Devnet.proof_context(),
        )
        .expect("create a real cryptographic output");

        let light = LightOutput {
            height: 4,
            timestamp: 1000,
            commit: hex::encode(out.commit.0),
            ephemeral_pk: hex::encode(out.ephemeral_pk),
            output_pk: hex::encode(out.output_pk),
            view_tag: out.view_tag,
            payload: hex::encode(out.payload),
            coinbase: false,
        };

        (Wallet::in_memory(NetworkId::Devnet, keys, 0), light)
    }

    #[test]
    fn checkpoint_scan_records_anchor_and_rejects_repeat() {
        let (mut wallet, light) = fixture();
        let hash = "ab".repeat(32);

        assert_eq!(
            wallet
                .ingest_authenticated_checkpoint_outputs(&[light], 10, &hash)
                .unwrap(),
            1
        );

        assert_eq!(wallet.scanned_to(), 10);
        assert_eq!(wallet.scan_anchor(), hash);
        assert_eq!(wallet.outputs().len(), 1);

        assert!(wallet
            .ingest_authenticated_checkpoint_outputs(&[], 10, &hash)
            .is_err());
    }

    #[test]
    fn checkpoint_scan_rejects_duplicate_history_before_mutating() {
        let (mut wallet, light) = fixture();

        assert!(wallet
            .ingest_authenticated_checkpoint_outputs(&[light.clone(), light], 10, &"cd".repeat(32))
            .is_err());

        assert_eq!(wallet.scanned_to(), 0);
        assert!(wallet.scan_anchor().is_empty());
        assert!(wallet.outputs().is_empty());
    }

    #[test]
    fn checkpoint_bridge_requires_the_real_parent_hash() {
        let keys = WalletKeys::generate();
        let address = keys.address();

        let mut chain = nightfall_consensus::Chain::new_fair(NetworkId::Devnet).unwrap();

        let now = nightfall_storage::now_unix();

        chain.mine_block(&address, vec![], now).unwrap();
        chain.mine_block(&address, vec![], now + 15).unwrap();

        let genesis = &chain.blocks[0];
        let original = &genesis.body.outputs[0];

        let first = LightOutput {
            height: 0,
            timestamp: genesis.header.timestamp_unix,
            commit: hex::encode(original.commit.0),
            ephemeral_pk: hex::encode(original.ephemeral_pk),
            output_pk: hex::encode(original.output_pk),
            view_tag: original.view_tag,
            payload: hex::encode(&original.payload),
            coinbase: original.features.is_coinbase(),
        };

        let mut wallet = Wallet::in_memory(NetworkId::Devnet, keys, 0);

        wallet
            .ingest_authenticated_checkpoint_outputs(&[first], 0, &genesis.hash().to_hex())
            .unwrap();

        let mut wrong = chain.blocks[1].clone();
        wrong.header.prev_hash.0[0] ^= 1;

        assert!(wallet.scan_blocks_after_checkpoint(&[wrong]).is_err());

        assert_eq!(wallet.scanned_to(), 0);

        wallet
            .scan_blocks_after_checkpoint(&chain.blocks[1..2])
            .unwrap();

        assert_eq!(wallet.scanned_to(), 1);
    }
}
