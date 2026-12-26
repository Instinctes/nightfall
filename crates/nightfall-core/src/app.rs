//! Application shell: state, background sync, navigation.

use crate::address_book::AddressBook;
use crate::onboarding::Onboarding;
use crate::theme::*;
use crate::tray::{Tray, TrayAction};
use crate::views;
use crate::wallet_state::Custody;
use crate::wallet_state::WalletState;
use crate::widgets::*;
use eframe::egui::{self, Color32, RichText, Rounding, Stroke, Vec2, ViewportCommand};
use nightfall_node::{NodeConfig, NodeHandle, StatusSnap};
use nightfall_storage::now_unix;
use nightfall_types::{NetworkId, DARKS_PER_NIGHT};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroize;

/// Default fee: 0.001 NIGHT. Burned in full.
pub const DEFAULT_FEE_DARKS: u64 = DARKS_PER_NIGHT / 1_000;

/// Desktop build. Not the protocol — that is `PROTOCOL_VERSION`.
pub const WALLET_VERSION: &str = match option_env!("NIGHTFALL_DEV_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
pub const IS_DEV_BUILD: bool = option_env!("NIGHTFALL_DEV_VERSION").is_some()
    || option_env!("NIGHTFALL_DEV_PROFILE").is_some();
/// The isolated preview cannot inherit the historical mainnet opt-in.
pub const IS_ISOLATED_DEV_PROFILE: bool = option_env!("NIGHTFALL_DEV_PROFILE").is_some();
pub const DEV_DATA_SUBDIR: &str = if IS_ISOLATED_DEV_PROFILE {
    "wallet-1.0.0-dev.2"
} else {
    "wallet-1.0-dev"
};

/// A development build that is allowed to open mainnet.
///
/// Off unless `NIGHTFALL_DEV_MAINNET` was set when the binary was compiled, so
/// the permission belongs to one artifact rather than to a command line: a dev
/// build that escapes cannot be talked into mainnet by an argument, and you
/// can tell which kind you are holding without running it.
///
/// This exists because the operator asked for a build that opens their real
/// wallet. It is not a step toward shipping development builds on mainnet.
///
/// # What such a build does to a 0.9.5 wallet
///
/// 1.0 adds a `invoices` field to the wallet file, and that file refuses
/// unknown fields. So once a 1.0 build has *saved*, the released 0.9.5 app can
/// no longer read that wallet — it is a one-way door, and the way back is an
/// encrypted backup made beforehand. The banner in `mainnet_dev_warning` says
/// so on every page, and the build's own README says it first.
pub const IS_DEV_MAINNET: bool =
    !IS_ISOLATED_DEV_PROFILE && option_env!("NIGHTFALL_DEV_MAINNET").is_some();

/// Fast start is offered when the node is at least this far behind. Closer
/// than that, fetching the rest from peers is quicker than a 700 MB download.
pub const FAST_START_MIN_GAP: u64 = 20_000;

/// Where a fast start is: fetching the published chain archive and handing
/// it to the node, instead of pulling every block from peers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FastStart {
    #[default]
    Idle,
    /// Reading the description of the current archive.
    Asking,
    Downloading {
        done: u64,
        total: u64,
    },
    /// The node is checking the downloaded blocks.
    Checking {
        done: u64,
        total: u64,
    },
    Done {
        blocks: u64,
    },
    Failed(String),
}

impl FastStart {
    pub fn is_running(&self) -> bool {
        matches!(
            self,
            Self::Asking | Self::Downloading { .. } | Self::Checking { .. }
        )
    }
}

/// Whether a node at `tip` is far enough behind for a fast start to pay off.
///
/// `best_peer` is zero until a peer has reported its height, which on a fresh
/// install is exactly when the offer matters most. The newest checkpoint in
/// this build is a height the chain is known to have reached, so it stands in.
pub fn fast_start_worthwhile(tip: u64, best_peer: u64) -> bool {
    let known_height = best_peer.max(nightfall_types::highest_checkpoint_height());
    tip.saturating_add(FAST_START_MIN_GAP) < known_height
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Dashboard,
    Send,
    Receive,
    Activity,
    Mining,
    Network,
    Settings,
}

impl View {
    pub const ALL: [(View, &'static str); 7] = [
        (View::Dashboard, "Dashboard"),
        (View::Send, "Send"),
        (View::Receive, "Receive"),
        (View::Activity, "Activity"),
        (View::Mining, "Mining"),
        (View::Network, "Network"),
        (View::Settings, "Settings"),
    ];

    /// Glance pages fill the panel. Forms stop stretching at a readable width.
    ///
    /// This cap is applied to banners *and* the page together. Capping the
    /// page alone left Settings' cards inset under a full-bleed scan warning,
    /// and wrapping Dashboard in the same cap left a dead strip down the right.
    pub fn content_max_width(self) -> f32 {
        match self {
            View::Send | View::Settings => 720.0,
            _ => f32::INFINITY,
        }
    }
}

/// Sampled hashrate, derived from the node's cumulative hash counter.
#[derive(Default)]
pub struct HashrateMeter {
    last_total: u64,
    last_at: Option<Instant>,
    pub current: f64,
    pub history: Vec<f64>,
}

impl HashrateMeter {
    pub fn sample(&mut self, total: u64) {
        let now = Instant::now();
        if let Some(prev) = self.last_at {
            let dt = now.duration_since(prev).as_secs_f64();
            if dt >= 0.9 {
                let delta = total.saturating_sub(self.last_total) as f64;
                // Light smoothing so the number is readable rather than jumpy.
                let instant = delta / dt;
                self.current = if self.current == 0.0 {
                    instant
                } else {
                    self.current * 0.6 + instant * 0.4
                };
                self.history.push(self.current);
                if self.history.len() > 120 {
                    self.history.remove(0);
                }
                self.last_total = total;
                self.last_at = Some(now);
            }
        } else {
            self.last_total = total;
            self.last_at = Some(now);
        }
    }
}

type StatusReply = Arc<Mutex<Option<Result<StatusSnap, String>>>>;

pub struct App {
    pub network: NetworkId,
    pub datadir: PathBuf,
    pub node: Option<Arc<NodeHandle>>,
    pub wallet: Arc<Mutex<WalletState>>,
    pub vault_ui: crate::vault_ui::VaultUi,
    pub wallet_paused: Arc<AtomicBool>,
    /// Serializes short snapshot/commit operations with frames. Trial decryption
    /// happens on an isolated wallet without holding this gate.
    pub wallet_scan_access: Arc<Mutex<()>>,
    data_lock: Option<Arc<nightfall_storage::dirlock::DirLock>>,
    pub view: View,

    pub status: Option<StatusSnap>,
    pub status_error: Option<String>,
    pub last_status_poll: Option<Instant>,

    pub hashrate: HashrateMeter,
    pub toasts: Toasts,

    /// Dev-only page capture. `None` in every normal run — see `ui_shots`.
    pub shots: Option<crate::ui_shots::Shots>,

    /// Set by the background sync thread when new outputs arrive.
    pub sync_signal: Arc<Mutex<Option<Result<u32, String>>>>,
    pub syncing: Arc<AtomicBool>,
    scan_repair_epoch: Arc<AtomicU64>,
    observed_repair_epoch: u64,
    pub startup_complete: bool,
    startup_ready_since: Option<Instant>,
    startup_connection_view: bool,
    /// When the node was first seen stuck on a fork it will not follow.
    /// Drives the explanation on the startup screen.
    fork_stall_since: Option<Instant>,
    /// How many released payments the owner has already been told about.
    observed_released: u64,
    pending_status: Option<StatusReply>,
    pub last_sync_at: Option<u64>,
    /// A detected scan failure remains visible until a successful canonical
    /// scan; it must not disappear with a toast or a successful node poll.
    pub wallet_sync_error: Option<String>,
    pub retry_payment: Option<String>,

    // Send form
    pub send_to: String,
    pub send_amount: String,
    pub send_memo: String,
    pub send_fee: u64,
    pub send_confirm: bool,
    pub send_busy: bool,

    // Settings
    pub reveal_seed: bool,
    pub reveal_mnemonic: bool,
    pub reveal_view_key: bool,
    pub backup_acked: bool,
    pub recovery_studio: crate::recovery_studio::RecoveryStudio,
    pub resync_confirm: bool,
    pub legacy_pruned_required: bool,
    legacy_pruned_confirm: bool,
    legacy_pruned_busy: bool,
    legacy_pruned_result: Arc<Mutex<Option<Result<String, String>>>>,
    /// Progress of a fast start, written by its worker thread.
    pub fast_start: Arc<Mutex<FastStart>>,
    fast_start_cancel: Arc<AtomicBool>,
    /// Whether this node may make the direct download a fast start needs.
    /// Decided once when the node starts: the waiting screen must not take
    /// the node's lock to ask.
    pub fast_start_allowed: bool,
    /// The receive address, remembered for the waiting screen so it does not
    /// disappear whenever the scanner holds the wallet.
    startup_address: Option<String>,
    pub close_to_tray: bool,
    pub prune: bool,
    /// Ask the router to forward the P2P port (UPnP). Off by default.
    pub upnp: bool,
    pub mining_threads: usize,
    /// Local GPU build: mine with the Apple GPU instead of CPU threads.
    pub gpu_mining: bool,
    pub want_quit: bool,
    pub window_hidden: bool,

    // Activity filter
    pub activity_filter: String,

    // Proof Card. `proof_input` holds a receipt someone pasted, or the one
    // this wallet just produced — the owner is shown the same card the person
    // receiving it will see, because "show exactly what is revealed" means
    // showing it before it is handed over, not after.
    pub proof_input: String,
    pub proof_result: Option<Result<nightfall_wallet::ReceiptProof, String>>,
    /// Set when a receipt was just produced, so the card scrolls into view.
    pub proof_scroll: bool,

    // Counter — the till's "add an invoice" form. The invoices themselves live
    // in the wallet's encrypted snapshot, not here.
    pub till_reference: String,
    pub till_amount: String,
    pub till_description: String,
    pub till_confirmations: u64,
    pub till_expiry_hours: u64,

    // Air. `air_pending` is the request this online side wrote and is waiting
    // for an answer to; `air_frames` is whatever this side is currently showing
    // as animated QR. The nonce log is what stops a signed package being
    // broadcast twice — see `nightfall_wallet::air`.
    pub air_input: String,
    pub air_pending: Option<nightfall_wallet::air::Intent>,
    pub air_incoming: Option<nightfall_wallet::air::Intent>,
    pub air_frames: Vec<String>,
    pub air_frame_at: usize,
    pub air_last_tick: Option<Instant>,
    pub air_log: nightfall_wallet::air::NonceLog,
    pub air_note: Option<String>,
    pub air_error: Option<String>,

    // Network
    pub peer_input: String,
    pub proxy_input: String,
    pub chain_check: Option<ChainCheck>,
    pub chain_check_busy: Arc<AtomicBool>,

    // Address book
    pub address_book: AddressBook,
    pub book_name: String,
    pub book_addr: String,

    // Atomic swap between NIGHT and Bitcoin was carried through most of the
    // 1.0.0 cycle and withdrawn before release. `docs/SWAP-WITHDRAWN.md` has
    // the reasoning. Its state lived here; nothing replaced it.
    /// First observation of the chain load: (when, how many blocks).
    ///
    /// The estimate is built from what this machine is actually doing, not
    /// from a constant. Verification speed depends on the CPU and on how
    /// memory-hard the proof of work is, and a hard-coded "about 15 minutes"
    /// is wrong on most machines and insulting on a slow one.
    pub load_started: Option<(Instant, u64)>,

    pub onboarding: Option<Onboarding>,
    /// A failed load must not look like a zero-balance wallet or first run.
    pub wallet_load_error: Option<String>,
    tray: Option<Tray>,
    pending_chain_check: Option<Arc<Mutex<Option<ChainCheck>>>>,
    /// History ids already observed, so a lock/unlock does not chime for old coins.
    activity_seen: std::collections::HashSet<String>,
    activity_primed: bool,
    /// Context time when a receive/mine flash started.
    coin_flash_at: Option<f64>,
    rewards: crate::reward::Rewards,
    pub reward_sound: bool,
    pub reward_sound_error: Option<String>,
    /// Settings → Window: stop every animation. Saved like the reward sound.
    pub reduce_motion: bool,
    /// Stars and paper for a found block or a payment that left.
    confetti: crate::fx::Confetti,
    /// The island's news and when it arrived (context time).
    island_news: Option<(String, f64)>,
    /// The page on screen and when it arrived, for the page transition.
    page_since: (View, f64),
    /// ⌘K: the query typed so far, while the palette is open.
    palette: Option<String>,
    palette_pick: usize,
    /// When the last celebration burst, so a run of blocks is one party.
    last_burst: f64,
    /// When this wallet last found a block (context time), for the shockwave
    /// on the Mining page.
    pub block_found_at: Option<f64>,
}

#[derive(Clone)]
pub struct ChainCheck {
    pub our_tip: String,
    pub our_height: u64,
    pub public_tip: String,
    pub public_height: u64,
    pub genesis: String,
    pub verdict: ChainMatch,
    pub error: Option<String>,
}

/// How our chain relates to the tip the public seed reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainMatch {
    /// The seed's tip is our block at that height; we are this far past it.
    Same { ahead: u64 },
    /// The seed is higher, so its tip says nothing about our blocks yet.
    Behind { by: u64 },
    /// We have a different block at the seed's height.
    Different,
}

/// The public tip is a snapshot, and blocks arrive every few seconds. Until
/// 2.0.2 only the two tips were compared, so being one block apart was shown
/// as "Different tip" and read as a fork by people whose node was fine.
/// `ours_there` is our own block hash at the public height.
pub fn match_public_tip(
    our_height: u64,
    public_tip: &str,
    public_height: u64,
    ours_there: Option<&str>,
) -> ChainMatch {
    match ours_there {
        Some(hash) if hash.eq_ignore_ascii_case(public_tip) => ChainMatch::Same {
            ahead: our_height.saturating_sub(public_height),
        },
        _ if public_height > our_height => ChainMatch::Behind {
            by: public_height - our_height,
        },
        _ => ChainMatch::Different,
    }
}

impl App {
    #[cfg(test)]
    pub fn new(network: NetworkId, datadir: PathBuf) -> Self {
        Self::construct(network, datadir, None)
    }

    pub fn with_data_lock(
        network: NetworkId,
        lock: Arc<nightfall_storage::dirlock::DirLock>,
    ) -> Self {
        let datadir = lock
            .path()
            .parent()
            .expect("directory lock has a parent")
            .to_path_buf();
        Self::construct(network, datadir, Some(lock))
    }

    fn construct(
        network: NetworkId,
        datadir: PathBuf,
        data_lock: Option<Arc<nightfall_storage::dirlock::DirLock>>,
    ) -> Self {
        let has_seed = WalletState::seed_exists(&datadir);
        let mut wallet_load_error = None;
        let wallet = if has_seed {
            let opened = (|| {
                if nightfall_wallet::vault_required(&datadir, "core.seed")? {
                    let lock = data_lock.clone().ok_or_else(|| anyhow::anyhow!("Vault requires the data-directory lock. Restart Core with a compatible build."))?;
                    WalletState::open_vault(lock, network)
                } else {
                    WalletState::load_or_create(&datadir, network)
                }
            })();
            match opened {
                Ok(w) => w,
                Err(e) => {
                    tracing::error!("wallet: {e}");
                    wallet_load_error = Some(e.to_string());
                    WalletState::empty()
                }
            }
        } else {
            WalletState::empty()
        };

        let proxy_input = load_proxy(&datadir);
        let mining_threads = load_mining_threads(&datadir);
        let custody = wallet.custody();
        let has_snapshot = wallet.has_vault_snapshot();
        let initial_restore = wallet.awaiting_initial_restore();
        let mut vault_ui = crate::vault_ui::VaultUi::default();
        vault_ui.custody = custody;
        vault_ui.has_snapshot = has_snapshot;
        vault_ui.auto_lock = load_auto_lock(&datadir);
        let mut app = Self {
            network,
            datadir: datadir.clone(),
            node: None,
            wallet: Arc::new(Mutex::new(wallet)),
            vault_ui,
            wallet_paused: Arc::new(AtomicBool::new(!matches!(
                custody,
                Custody::Legacy | Custody::Unlocked
            ))),
            data_lock,
            view: View::Dashboard,
            status: None,
            status_error: None,
            last_status_poll: None,
            hashrate: HashrateMeter::default(),
            toasts: Toasts::default(),
            shots: crate::ui_shots::Shots::from_env(),
            sync_signal: Arc::new(Mutex::new(None)),
            wallet_scan_access: Arc::new(Mutex::new(())),
            syncing: Arc::new(AtomicBool::new(false)),
            scan_repair_epoch: Arc::new(AtomicU64::new(0)),
            observed_repair_epoch: 0,
            startup_complete: false,
            startup_ready_since: None,
            startup_connection_view: false,
            fork_stall_since: None,
            observed_released: 0,
            pending_status: None,
            last_sync_at: None,
            wallet_sync_error: None,
            retry_payment: None,
            send_to: String::new(),
            send_amount: String::new(),
            send_memo: String::new(),
            send_fee: DEFAULT_FEE_DARKS,
            send_confirm: false,
            send_busy: false,
            reveal_seed: false,
            reveal_mnemonic: false,
            reveal_view_key: false,
            backup_acked: load_backup_acked(&datadir),
            recovery_studio: Default::default(),
            resync_confirm: false,
            legacy_pruned_required: false,
            legacy_pruned_confirm: false,
            legacy_pruned_busy: false,
            legacy_pruned_result: Arc::new(Mutex::new(None)),
            fast_start: Arc::new(Mutex::new(FastStart::Idle)),
            fast_start_cancel: Arc::new(AtomicBool::new(false)),
            fast_start_allowed: false,
            startup_address: None,
            close_to_tray: load_close_to_tray(&datadir),
            prune: load_flag(&datadir, "prune", false),
            upnp: load_flag(&datadir, "upnp", false),
            mining_threads,
            gpu_mining: nightfall_node::runtime::GPU_AVAILABLE
                && load_flag(&datadir, "gpu_mining", false),
            want_quit: false,
            window_hidden: false,
            activity_filter: String::new(),
            proof_input: String::new(),
            proof_result: None,
            proof_scroll: false,
            till_reference: String::new(),
            till_amount: String::new(),
            till_description: String::new(),
            till_confirmations: std::fs::read_to_string(datadir.join("till-confirmations"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|n| (1..=10000).contains(n))
                .unwrap_or(10),
            till_expiry_hours: 0,
            air_input: String::new(),
            air_pending: None,
            air_incoming: None,
            air_frames: Vec::new(),
            air_frame_at: 0,
            air_last_tick: None,
            air_log: nightfall_wallet::air::NonceLog::new(),
            air_note: None,
            air_error: None,
            peer_input: String::new(),
            proxy_input,
            chain_check: None,
            chain_check_busy: Arc::new(AtomicBool::new(false)),
            address_book: AddressBook::load(&datadir),
            book_name: String::new(),
            book_addr: String::new(),
            load_started: None,
            onboarding: if initial_restore {
                Some(Onboarding::resume())
            } else if has_seed {
                None
            } else {
                Some(Onboarding::Choice)
            },
            wallet_load_error,
            tray: None,
            pending_chain_check: None,
            activity_seen: std::collections::HashSet::new(),
            activity_primed: false,
            coin_flash_at: None,
            rewards: Default::default(),
            reward_sound: load_flag(&datadir, "reward_sound", true),
            reward_sound_error: None,
            reduce_motion: load_flag(&datadir, "reduce_motion", false),
            confetti: Default::default(),
            island_news: None,
            page_since: (View::Dashboard, -10.0),
            palette: None,
            palette_pick: 0,
            last_burst: f64::MIN,
            block_found_at: None,
        };
        if custody == Custody::Legacy && app.wallet_load_error.is_none() {
            app.start_node();
        }
        app
    }

    fn start_node(&mut self) {
        // This check runs before NodeHandle starts asynchronous replay. A
        // failed legacy load must not leave Core's Resync button stranded.
        let store = nightfall_storage::ChainStore::new(&self.datadir);

        if store.legacy_pruned_recovery_required(self.network) {
            let migrated = if self.data_lock.is_some()
                && store.legacy_pruned_migration_candidate(self.network)
            {
                match store.load_or_new(self.network) {
                    Ok(_) => true,
                    Err(error) => {
                        tracing::warn!("Legacy pruned migration refused: {error:#}");
                        false
                    }
                }
            } else {
                false
            };

            if !migrated {
                self.legacy_pruned_required = true;
                self.status_error = Some("Legacy pruned chain needs a backed-up resync".into());
                return;
            }
        }
        self.legacy_pruned_required = false;
        self.status_error = None;
        let miner = self.wallet.lock().ok().and_then(|w| w.address());

        let mut cfg = NodeConfig {
            network: self.network,
            datadir: self.datadir.clone(),
            p2p_listen: arg_or(
                "--listen",
                format!("0.0.0.0:{}", self.network.default_p2p_port()),
            ),
            rpc_listen: arg_or(
                "--rpc-listen",
                format!("127.0.0.1:{}", self.network.default_rpc_port()),
            ),
            connect: {
                let mut v = args_all("--connect");
                if v.is_empty() {
                    if let Ok(s) = std::env::var("SEED_NODE") {
                        v = s
                            .split(',')
                            .map(|x| x.trim().to_string())
                            .filter(|x| !x.is_empty())
                            .collect();
                    }
                }
                v
            },
            // Mining starts off. The user turns it on deliberately.
            mine: false,
            miner,
            mobile_listen: None,
            peers_url: std::env::var("NIGHTFALL_PEERS_URL").ok(),
            // A desktop wallet wants peers, not petitioners.
            introducer: false,
            prune: load_flag(&self.datadir, "prune", false),
            proxy: {
                let from_env = std::env::var("NIGHTFALL_PROXY").ok();
                if from_env.as_ref().map(|s| !s.is_empty()).unwrap_or(false) {
                    from_env
                } else if self.proxy_input.trim().is_empty() {
                    None
                } else {
                    Some(self.proxy_input.trim().to_string())
                }
            },
        };

        // Local preview builds never inherit production peer/proxy environment
        // settings or bind publicly. Devnet has no hard-coded seed nodes.
        if IS_DEV_BUILD {
            cfg.p2p_listen = "127.0.0.1:0".into();
            cfg.rpc_listen = "127.0.0.1:0".into();
            cfg.connect.clear();
            cfg.peers_url = Some("off".into());
            cfg.proxy = Some("off".into());
        }
        match NodeHandle::start(cfg) {
            Ok(h) => {
                h.set_mining_threads(self.mining_threads);
                self.fast_start_allowed = self.network == NetworkId::Mainnet
                    && !IS_DEV_BUILD
                    && h.direct_downloads_allowed();
                if self.upnp && !IS_DEV_BUILD {
                    h.enable_upnp();
                }
                h.set_gpu_mining(self.gpu_mining);
                let handle = Arc::new(h);
                self.node = Some(Arc::clone(&handle));
                self.spawn_sync_worker(handle);
            }
            Err(e) => {
                self.status_error = Some(format!("{e}"));
                tracing::error!("node failed to start: {e}");
            }
        }
    }

    pub fn show_onboarding(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if let Some(error) = &self.vault_ui.error {
            ui.colored_label(DANGER, error);
        }
        let available =
            cfg!(any(unix, windows)) && self.data_lock.is_some() && !self.vault_ui.busy();
        let request = self
            .onboarding
            .as_mut()
            .and_then(|setup| setup.show_panel(ui, available, self.network));
        if let Some(request) = request {
            self.vault_ui.start_provision(
                self.wallet.clone(),
                self.wallet_paused.clone(),
                self.data_lock.clone(),
                self.network,
                request,
                ctx.clone(),
            );
        }
    }

    pub fn ack_backup(&mut self) {
        self.backup_acked = true;
        save_flag(&self.datadir, "backup_acked", true);
    }

    pub fn set_close_to_tray(&mut self, on: bool) {
        self.close_to_tray = on;
        save_flag(&self.datadir, "close_to_tray", on);
    }

    pub fn set_prune(&mut self, on: bool, ctx: &egui::Context) {
        if !on && self.prune {
            if let Some(s) = &self.status {
                if s.pruned {
                    self.toasts.error(
                        ctx,
                        "Already pruned — Resync chain from a seed to store full history again",
                    );
                    return;
                }
            }
        }
        self.prune = on;
        save_flag(&self.datadir, "prune", on);
        if let Some(node) = &self.node {
            if let Err(e) = node.set_prune(on) {
                self.toasts.error(ctx, e.to_string());
            } else if on {
                self.toasts.info(
                    ctx,
                    "Prune on — bodies older than 500 blocks will be dropped",
                );
            }
        }
    }

    pub fn set_upnp(&mut self, on: bool, ctx: &egui::Context) {
        self.upnp = on;
        save_flag(&self.datadir, "upnp", on);
        self.toasts.info(
            ctx,
            if on {
                "UPnP on — the router is asked at the next start"
            } else {
                "UPnP off from the next start. A mapping that is already open closes when the wallet quits."
            },
        );
    }

    pub fn set_mining_threads(&mut self, n: usize) {
        let n = n.clamp(1, 64);
        self.mining_threads = n;
        save_mining_threads(&self.datadir, n);
        if let Some(node) = &self.node {
            node.set_mining_threads(n);
        }
    }

    pub fn set_gpu_mining(&mut self, on: bool) {
        let on = on && nightfall_node::runtime::GPU_AVAILABLE;
        self.gpu_mining = on;
        save_flag(&self.datadir, "gpu_mining", on);
        if let Some(node) = &self.node {
            node.set_gpu_mining(on);
        }
    }

    pub fn set_reward_sound(&mut self, enabled: bool) {
        use std::io::Write;
        let result = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.datadir)?;
            let mut file = std::fs::File::create(self.datadir.join("reward_sound"))?;
            file.write_all(if enabled { b"1" } else { b"0" })?;
            file.sync_all()
        })();
        match result {
            Ok(()) => {
                self.reward_sound = enabled;
                self.reward_sound_error = None;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot save reward sound preference");
                self.reward_sound_error = Some(
                    "The sound setting could not be saved. Check the data folder permissions."
                        .into(),
                );
            }
        }
    }

    /// Settings → Vault → Auto-lock. Applies at once; if it cannot be saved
    /// the next start falls back to the default, which locks on leaving.
    pub fn set_auto_lock(&mut self, mode: crate::vault_ui::AutoLock) {
        use std::io::Write;
        self.vault_ui.auto_lock = mode;
        self.vault_ui.touch();
        let saved = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.datadir)?;
            let mut file = std::fs::File::create(self.datadir.join("auto_lock"))?;
            file.write_all(mode.key().as_bytes())?;
            file.sync_all()
        })();
        if let Err(error) = saved {
            tracing::warn!(%error, "cannot save the auto-lock preference");
            self.vault_ui.error = Some(
                "The auto-lock setting applies now but could not be saved. Check the data folder permissions."
                    .into(),
            );
        }
    }

    /// Settings → Window → Reduce motion. A preference, not a security
    /// setting: if it cannot be saved it still applies for this session.
    pub fn set_reduce_motion(&mut self, on: bool) {
        use std::io::Write;
        self.reduce_motion = on;
        let saved = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.datadir)?;
            let mut file = std::fs::File::create(self.datadir.join("reduce_motion"))?;
            file.write_all(if on { b"1" } else { b"0" })?;
            file.sync_all()
        })();
        if let Err(error) = saved {
            tracing::warn!(%error, "cannot save the motion preference");
        }
    }

    /// Confetti, at most once every 25 seconds: a devnet or a lucky streak
    /// finds blocks faster than anyone wants paper falling on the page.
    fn celebrate(&mut self, ctx: &egui::Context, at: egui::Pos2, colours: &[Color32]) {
        let now = ctx.input(|i| i.time);
        if now - self.last_burst >= 25.0 {
            self.last_burst = now;
            self.confetti.burst(at, colours);
        }
    }

    /// Put a line of news in the island for a few seconds.
    pub fn announce(&mut self, ctx: &egui::Context, text: impl Into<String>) {
        self.island_news = Some((text.into(), ctx.input(|i| i.time)));
        ctx.request_repaint();
    }

    pub fn resync_chain(&mut self, ctx: &egui::Context) {
        if self.legacy_pruned_required {
            self.toasts
                .error(ctx, "Use the legacy pruned recovery confirmation instead");
            return;
        }
        let Some(node) = self.node.clone() else {
            self.toasts.error(ctx, "Node is not running");
            return;
        };
        // The chain file only. The wallet is not reset and nothing is
        // re-sent: once the node has the network's chain again, the
        // background scan reconciles the wallet against it automatically —
        // the same path an ordinary reorg takes, which keeps pending payments,
        // invoices and reservations.
        //
        // 1.0.5 rescanned the wallet here as well, and a rescan is refused
        // while any payment is pending. A node stuck on a dead branch with a
        // pending payment — the usual pair, because the payment spent coins
        // from that branch — therefore could not be resynced from the app at
        // all, and the startup screen gave no hint why it never finished.
        let access = self.wallet_scan_access.clone();
        let signal = self.sync_signal.clone();
        self.resync_confirm = false;
        self.startup_complete = false;
        self.startup_connection_view = false;
        self.startup_ready_since = None;
        self.last_sync_at = None;
        self.fork_stall_since = None;
        std::thread::spawn(move || {
            // Not while a scan is copying the chain.
            let Ok(_access) = access.lock() else {
                return;
            };
            let result = node.resync_chain().map(|backup| {
                tracing::info!("chain resync: old chain kept at {}", backup.display());
                0u32
            });
            if let Err(error) = &result {
                if let Ok(mut slot) = signal.lock() {
                    *slot = Some(Err(format!("Chain resync failed: {error}")));
                }
            }
        });
        self.toasts.info(
            ctx,
            "Chain resync started. The old chain file is kept as a backup in the data folder. \
             Your wallet and keys stay; its history is checked again automatically once the \
             network's chain is downloaded.",
        );
    }

    /// Back up legacy chain state and preserve the wallet.
    pub fn recover_legacy_pruned(&mut self, ctx: &egui::Context) {
        if !self.legacy_pruned_required
            || !self.legacy_pruned_confirm
            || self.legacy_pruned_busy
            || self.node.is_some()
        {
            return;
        }

        let Some(lock) = self.data_lock.clone() else {
            self.toasts
                .error(ctx, "Core has no data-directory lock; recovery refused");
            return;
        };

        self.legacy_pruned_busy = true;
        self.legacy_pruned_confirm = false;

        let network = self.network;
        let dir = self.datadir.clone();
        let slot = self.legacy_pruned_result.clone();
        let repaint = ctx.clone();

        std::thread::spawn(move || {
            let _lock = lock; // The one-writer lock stays held throughout.

            let result = (|| -> anyhow::Result<String> {
                let opts = nightfall_node::recovery::RecoverOpts {
                    datadir: dir.clone(),
                    network,
                    force: true,
                };

                nightfall_node::recovery::precheck(&opts, true, true)?;

                anyhow::ensure!(
                    nightfall_storage::ChainStore::new(&dir)
                        .legacy_pruned_recovery_required(network),
                    "the datadir is no longer an eligible legacy pruned chain"
                );

                let report = nightfall_node::recovery::recover_stalled_fork(&opts)?;
                Ok(report.backup_dir.display().to_string())
            })()
            .map_err(|e| format!("{e:#}"));

            if let Ok(mut answer) = slot.lock() {
                *answer = Some(result);
            }

            repaint.request_repaint();
        });
    }

    fn finish_legacy_pruned_recovery(&mut self, ctx: &egui::Context) {
        let result = self
            .legacy_pruned_result
            .try_lock()
            .ok()
            .and_then(|mut result| result.take());

        if let Some(result) = result {
            self.legacy_pruned_busy = false;

            match result {
                Ok(backup) => {
                    self.legacy_pruned_required = false;
                    self.toasts.info(
                        ctx,
                        format!(
                        "Legacy chain backed up in {backup}. Wallet preserved. Resync from genesis."
                    ),
                    );
                    self.start_node();
                }

                Err(error) => {
                    self.status_error = Some(format!(
                        "Legacy pruned recovery refused: {error}. Keep the backup and journal."
                    ));
                }
            }
        }
    }

    ///
    /// Fetch the published chain archive and continue from it.
    ///
    /// Runs on its own thread and reports through `self.fast_start`. The
    /// node keeps syncing from peers meanwhile and decides for itself whether
    /// the archive is valid and ahead; nothing here can make it accept a
    /// chain it would not have accepted from the network.
    pub fn start_fast_start(&mut self, ctx: &egui::Context) {
        let Some(node) = self.node.clone() else {
            self.toasts.error(ctx, "Node is not running");
            return;
        };
        if !self.fast_start_allowed {
            return;
        }
        {
            let mut state = self.fast_start.lock().unwrap_or_else(|e| e.into_inner());
            if state.is_running() {
                return;
            }
            *state = FastStart::Asking;
        }
        self.fast_start_cancel.store(false, Ordering::SeqCst);

        let state = self.fast_start.clone();
        let cancel = self.fast_start_cancel.clone();
        let access = self.wallet_scan_access.clone();
        let dir = self.datadir.join("chain-archive");

        let wallet = self.wallet.clone();
        let wallet_is_fresh = wallet
            .lock()
            .map(|w| w.checkpoint_fast_start_safe())
            .unwrap_or(false);

        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let set = |value: FastStart| {
                if let Ok(mut slot) = state.lock() {
                    *slot = value;
                }
                ctx.request_repaint();
            };
            let result = (|| -> anyhow::Result<u64> {
                use nightfall_node::bootstrap;
                let manifest = bootstrap::Manifest::fetch(&node.genesis_hex())?;
                if wallet_is_fresh && node.can_adopt_checkpoint_snapshot() {
                    match bootstrap::download_checkpoint(&manifest, &dir, &cancel, |done, total| {
                        set(FastStart::Downloading { done, total })
                    }) {
                        Ok(Some(snapshot)) => {
                            let _access = access
                                .lock()
                                .map_err(|_| anyhow::anyhow!("wallet scan lock poisoned"))?;

                            anyhow::ensure!(!cancel.load(Ordering::SeqCst), "download cancelled");

                            // A download can take minutes. Recheck the wallet
                            // while scan commits and UI mutations are excluded.
                            // The node also rechecks its chain under its mutex.
                            let still_fresh = wallet
                                .lock()
                                .map_err(|_| anyhow::anyhow!("wallet lock poisoned"))?
                                .checkpoint_fast_start_safe();

                            if still_fresh && node.can_adopt_checkpoint_snapshot() {
                                set(FastStart::Checking {
                                    done: 0,
                                    total: manifest
                                        .checkpoint
                                        .as_ref()
                                        .map(|c| c.height)
                                        .unwrap_or(0),
                                });

                                // Once adoption is attempted, do not fall back
                                // automatically: an interrupted commit may need recovery.
                                let adopted = node.adopt_checkpoint_snapshot(&snapshot);
                                bootstrap::discard(&dir);
                                return adopted;
                            }

                            tracing::info!(
                                "wallet or node advanced during snapshot download; archive fallback"
                            );
                            bootstrap::discard(&dir.join("checkpoint"));
                        }

                        Ok(None) => {}

                        Err(error) if cancel.load(Ordering::SeqCst) => {
                            return Err(error);
                        }

                        Err(error) => {
                            tracing::warn!("snapshot unavailable; archive fallback: {error}");
                        }
                    }
                }

                bootstrap::download(&manifest, &dir, &cancel, |done, total| {
                    set(FastStart::Downloading { done, total })
                })?;
                set(FastStart::Checking {
                    done: 0,
                    total: manifest.height,
                });
                // Not while a scan is copying the chain.
                let _access = access
                    .lock()
                    .map_err(|_| anyhow::anyhow!("the wallet scanner stopped unexpectedly"))?;
                let adopted = node.adopt_chain_archive(&dir, |done, total| {
                    set(FastStart::Checking { done, total })
                });
                // Adopted, the node has written its own copy. Refused, the
                // file is of no use. Either way it is 700 MB to give back.
                bootstrap::discard(&dir);
                adopted
            })();
            match result {
                Ok(blocks) => {
                    tracing::info!("fast start: continuing from {blocks} blocks");
                    set(FastStart::Done { blocks });
                }
                Err(_) if cancel.load(Ordering::SeqCst) => set(FastStart::Idle),
                Err(error) => {
                    tracing::warn!("fast start failed: {error}");
                    set(FastStart::Failed(error.to_string()));
                }
            }
        });
    }

    /// Stop a running download. The part already fetched is kept, so starting
    /// again continues from there.
    pub fn cancel_fast_start(&mut self) {
        self.fast_start_cancel.store(true, Ordering::SeqCst);
    }

    pub fn start_chain_check(&mut self) {
        if self.chain_check_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let state = self.node.as_ref().map(|n| n.shared());
        // (tip, its height, our block at `at`), read together.
        let ours = move |at: u64| {
            let g = state.as_ref()?.lock().ok()?;
            let height = g.chain.tip_height()?.0;
            let there = g.chain.hash_at(at).map(|h| h.to_hex());
            Some((g.chain.tip_hash().to_hex(), height, there))
        };
        let busy = Arc::clone(&self.chain_check_busy);
        let slot: Arc<Mutex<Option<ChainCheck>>> = Arc::new(Mutex::new(None));
        let out = Arc::clone(&slot);
        std::thread::spawn(move || {
            let result = fetch_public_tip();
            let check = match result {
                Ok((public_tip, public_height, genesis)) => {
                    let (our_tip, our_height, there) = ours(public_height).unwrap_or_default();
                    let verdict =
                        match_public_tip(our_height, &public_tip, public_height, there.as_deref());
                    ChainCheck {
                        our_tip,
                        our_height,
                        public_tip,
                        public_height,
                        genesis,
                        verdict,
                        error: None,
                    }
                }
                Err(e) => ChainCheck {
                    our_tip: String::new(),
                    our_height: 0,
                    public_tip: String::new(),
                    public_height: 0,
                    genesis: String::new(),
                    verdict: ChainMatch::Different,
                    error: Some(e),
                },
            };
            if let Ok(mut g) = out.lock() {
                *g = Some(check);
            }
            busy.store(false, Ordering::SeqCst);
        });
        self.pending_chain_check = Some(slot);
    }

    fn take_chain_check(&mut self) {
        let Some(slot) = &self.pending_chain_check else {
            return;
        };
        let taken = slot.lock().ok().and_then(|mut g| g.take());
        if let Some(check) = taken {
            self.chain_check = Some(check);
            self.pending_chain_check = None;
        }
    }

    /// Wallet scanning runs off the UI thread — trial-decrypting every output on
    /// the chain must never stall a frame.
    ///
    /// The scan is tied to the node's tip, not to a timer. A 3-second poll
    /// meant a payment could sit on disk for three seconds after the block
    /// arrived, and a reorg could be missed for the same window. `wait_tip_change`
    /// wakes this thread the moment the chain moves; a 5-second timeout is
    /// only a safety net if a notify is lost.
    fn spawn_sync_worker(&self, node: Arc<NodeHandle>) {
        let wallet = Arc::clone(&self.wallet);
        let signal = Arc::clone(&self.sync_signal);
        let syncing = Arc::clone(&self.syncing);
        let paused = Arc::clone(&self.wallet_paused);
        let access = Arc::clone(&self.wallet_scan_access);
        let repair_epoch = Arc::clone(&self.scan_repair_epoch);
        let data_lock = self.data_lock.clone();

        std::thread::spawn(move || {
            let _data_lock = data_lock;
            let mut seen = node.tip_generation();
            // First pass: pick up whatever is already on disk.
            run_wallet_scan(
                &wallet,
                &node,
                &signal,
                &syncing,
                &paused,
                &access,
                &repair_epoch,
            );
            loop {
                seen = node.wait_tip_change(seen, Duration::from_secs(5));
                run_wallet_scan(
                    &wallet,
                    &node,
                    &signal,
                    &syncing,
                    &paused,
                    &access,
                    &repair_epoch,
                );
            }
        });
    }
}

/// Pending payments the background scan released because the current chain
/// can never confirm them. Read by the UI to tell the owner once.
pub(crate) static RELEASED_SENDS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn run_wallet_scan(
    wallet: &Arc<Mutex<WalletState>>,
    node: &NodeHandle,
    signal: &Arc<Mutex<Option<Result<u32, String>>>>,
    syncing: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
    access: &Arc<Mutex<()>>,
    repair_epoch: &AtomicU64,
) {
    if paused.load(Ordering::SeqCst) {
        return;
    }
    syncing.store(true, Ordering::SeqCst);
    let result = (|| -> anyhow::Result<u32> {
        let mut found = 0u32;
        loop {
            let (base, mut candidate) = {
                let _access = access
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scan lock poisoned"))?;
                let w = wallet
                    .lock()
                    .map_err(|_| anyhow::anyhow!("wallet lock poisoned"))?;
                anyhow::ensure!(
                    !paused.load(Ordering::SeqCst) && w.can_scan(),
                    "Wallet is locked."
                );
                w.scan_candidate()?
            };
            // Neither the live wallet nor the frame gate is held while the
            // chain is copied and outputs are decrypted. The saved UI remains
            // usable, and any concurrent edit is checked before publication.
            let status = node.status_snapshot()?;
            anyhow::ensure!(!status.loading, "Verifying the saved blockchain…");
            anyhow::ensure!(
                !status.reorg_in_flight,
                "Waiting for the node to finish changing branches…"
            );
            // A chain that ends below the wallet's scan only counts as changed
            // once the node has caught up with its peers: during an ordinary
            // download it is simply not there yet. After a resync off a dead
            // branch it is the expected state, and waiting would be for ever.
            let changed = candidate.chain_moved_under_scan(node)
                || (crate::wallet_state::chain_settled(node) && candidate.scanned_past_tip(node));
            let (count, more) = if changed {
                anyhow::ensure!(
                    status.blocks_behind == 0,
                    "Downloading the current chain before checking wallet history…"
                );
                (candidate.reconcile_with_chain(node)?, false)
            } else {
                candidate.scan_without_relay(node, 1)?
            };
            let relay = {
                let _access = access
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scan lock poisoned"))?;
                let mut w = wallet
                    .lock()
                    .map_err(|_| anyhow::anyhow!("wallet lock poisoned"))?;
                anyhow::ensure!(
                    !paused.load(Ordering::SeqCst) && w.can_scan(),
                    "Wallet is locked."
                );
                if !w.commit_scan(&base, candidate)? {
                    continue; // A payment or metadata edit won; scan its new state.
                }
                if changed {
                    repair_epoch.fetch_add(1, Ordering::SeqCst);
                    tracing::info!("wallet history reconciled in the background");
                }
                found = found.saturating_add(count);
                if more {
                    None
                } else {
                    // Only on the live wallet, only once the scan is complete:
                    // the rule depends on the wallet matching the node's tip.
                    match w.release_impossible_sends(node) {
                        Ok(0) => {}
                        Ok(n) => {
                            RELEASED_SENDS.fetch_add(n as u64, Ordering::SeqCst);
                        }
                        Err(error) => tracing::warn!("pending-payment check skipped: {error}"),
                    }
                    Some(w.scan_candidate()?.1)
                }
            };
            if let Some(relay) = relay {
                if !changed && !paused.load(Ordering::SeqCst) {
                    relay.relay_pending(node)?;
                }
                return Ok(found);
            }
        }
    })()
    .map_err(|e| e.to_string());
    syncing.store(false, Ordering::SeqCst);
    if let Ok(mut slot) = signal.lock() {
        *slot = Some(result);
    }
}

impl App {
    pub fn is_mining(&self) -> bool {
        self.node.as_ref().map(|n| n.is_mining()).unwrap_or(false)
    }

    pub fn set_mining(&self, on: bool) {
        if let Some(n) = &self.node {
            n.set_mining(on);
        }
    }

    pub fn apply_proxy(&mut self) -> anyhow::Result<()> {
        let trimmed = self.proxy_input.trim().to_string();
        if let Some(n) = &self.node {
            n.set_proxy(if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.as_str())
            })?;
        }
        save_proxy(&self.datadir, &trimmed);
        Ok(())
    }

    pub fn tip_height(&self) -> u64 {
        self.status.as_ref().map(|s| s.tip_height).unwrap_or(0)
    }

    pub fn maturity(&self) -> u64 {
        self.status
            .as_ref()
            .map(|s| s.coinbase_maturity)
            .unwrap_or(1_440)
    }

    fn poll_status(&mut self) {
        // Node snapshots include a UTXO commitment and can wait for replay.
        // Neither operation belongs on the UI thread.
        let reply = self
            .pending_status
            .as_ref()
            .and_then(|slot| slot.try_lock().ok().and_then(|mut reply| reply.take()));
        if let Some(reply) = reply {
            self.pending_status = None;
            match reply {
                Ok(status) => {
                    self.hashrate.sample(status.hashes_total);
                    if !status.mining {
                        self.hashrate.current = 0.0;
                    }
                    self.status = Some(status);
                    self.status_error = None;
                }
                Err(error) => self.status_error = Some(error),
            }
        }
        self.take_chain_check();
        let due = self
            .last_status_poll
            .map(|time| time.elapsed() >= Duration::from_millis(700))
            .unwrap_or(true);
        if due && self.pending_status.is_none() {
            if let Some(node) = self.node.clone() {
                self.last_status_poll = Some(Instant::now());
                let slot: StatusReply = Arc::new(Mutex::new(None));
                let output = slot.clone();
                std::thread::spawn(move || {
                    let result = node.status_snapshot().map_err(|error| error.to_string());
                    if let Ok(mut reply) = output.lock() {
                        *reply = Some(result);
                    }
                });
                self.pending_status = Some(slot);
            }
        }
    }

    fn startup_gate(&mut self, now: Instant) -> bool {
        if self.startup_complete
            || self.onboarding.is_some()
            || self.node.is_none()
            || self.shots.is_some()
        {
            return false;
        }
        let ready = self.wallet_sync_error.is_none()
            && self.last_sync_at.is_some()
            && self.status.as_ref().is_some_and(|status| {
                !status.loading
                    && !status.reorg_in_flight
                    && !status.stalled_on_fork
                    && status.blocks_behind == 0
                    && (self.network == NetworkId::Devnet || status.live_peers > 0)
                    && self.wallet.try_lock().ok().is_some_and(|wallet| {
                        wallet.scanned_to() == status.tip_height
                            && (wallet.scan_anchor() == status.tip
                                || (self.network == NetworkId::Devnet
                                    && status.blocks == 0
                                    && wallet.scan_anchor().is_empty()))
                    })
            });
        self.settle_startup(ready, now)
    }

    fn settle_startup(&mut self, ready: bool, now: Instant) -> bool {
        if self.startup_complete {
            return false;
        }
        if ready {
            let since = self.startup_ready_since.get_or_insert(now);
            if now.saturating_duration_since(*since) >= Duration::from_secs(2) {
                self.startup_complete = true;
                self.startup_connection_view = false;
                return false;
            }
        } else {
            self.startup_ready_since = None;
        }
        !self.startup_connection_view
    }

    pub fn coin_flash_amount(&self, ctx: &egui::Context) -> f32 {
        let Some(started) = self.coin_flash_at else {
            return 0.0;
        };
        let t = (ctx.input(|i| i.time) - started) as f32;
        if t >= 1.15 {
            0.0
        } else {
            ctx.request_repaint();
            (1.0 - t / 1.15).clamp(0.0, 1.0).powf(1.25)
        }
    }

    fn note_incoming(&mut self, ctx: &egui::Context) {
        let Ok(wallet) = self.wallet.lock() else {
            return;
        };
        if !matches!(
            wallet.custody(),
            crate::wallet_state::Custody::Unlocked | crate::wallet_state::Custody::Legacy
        ) {
            self.activity_primed = false;
            self.rewards.conceal();
            return;
        }
        let repair_epoch = self.scan_repair_epoch.load(Ordering::SeqCst);
        let repaired = repair_epoch != self.observed_repair_epoch;
        self.observed_repair_epoch = repair_epoch;
        let quiet = repaired
            || !self.startup_complete
            || self
                .status
                .as_ref()
                .is_some_and(|s| s.sync_hold != nightfall_node::SyncHold::Synced);
        if quiet {
            self.rewards.conceal();
            self.activity_primed = false;
            self.coin_flash_at = None;
        }
        self.rewards.observe(wallet.history(), quiet);
        let mut arrived = 0u64;
        for entry in wallet.history() {
            if !self.activity_seen.insert(entry.txid.clone()) {
                continue;
            }
            match entry.direction {
                nightfall_wallet::Direction::Received => {
                    arrived = arrived.saturating_add(entry.amount);
                }
                nightfall_wallet::Direction::Mined | nightfall_wallet::Direction::Sent => {}
            }
        }
        drop(wallet);
        if !self.activity_primed {
            self.activity_primed = true;
            return;
        }
        if arrived == 0 {
            return;
        }
        crate::feedback::play_coin_chime();
        self.coin_flash_at = Some(ctx.input(|i| i.time));
        ctx.request_repaint();
        let amount = arrived as f64 / DARKS_PER_NIGHT as f64;
        self.toasts
            .success(ctx, format!("Received {amount:.8} NIGHT"));
        self.announce(
            ctx,
            format!(
                "Payment received  {}",
                crate::reward::compact_amount(arrived)
            ),
        );
        let top = ctx.screen_rect().center_top() + Vec2::new(0.0, 150.0);
        self.celebrate(ctx, top, &[SUCCESS, CYAN, GRAD_A]);
    }

    fn drain_sync_signal(&mut self, _ctx: &egui::Context) {
        let taken = self.sync_signal.lock().ok().and_then(|mut s| s.take());
        if let Some(result) = taken {
            match result {
                Ok(n) => {
                    self.wallet_sync_error = None;
                    self.last_sync_at = Some(now_unix());
                    tracing::debug!(outputs = n, "wallet scan saved");
                }
                Err(e) => {
                    self.send_confirm = false;
                    if self.wallet_sync_error.as_deref() != Some(e.as_str()) {
                        tracing::warn!(error = %e, "wallet scan will retry in the background");
                    }
                    self.wallet_sync_error = Some(e);
                }
            }
        }
    }

    pub fn do_send(&mut self, ctx: &egui::Context) {
        if self.wallet_sync_error.is_some() {
            return; // The send controls stay disabled during background recovery.
        }
        let Some(node) = self.node.clone() else {
            self.toasts.error(ctx, "Node is not running");
            return;
        };

        let amount_darks = match parse_amount(&self.send_amount) {
            Ok(a) => a,
            Err(e) => {
                self.toasts.error(ctx, e);
                return;
            }
        };

        if self.vault_ui.busy() || self.wallet_paused.load(Ordering::SeqCst) {
            return;
        }
        self.vault_ui.start_payment(
            self.wallet.clone(),
            self.wallet_paused.clone(),
            crate::vault_ui::PaymentRequest {
                node,
                to: zeroize::Zeroizing::new(self.send_to.trim().to_string()),
                amount: amount_darks,
                fee: self.send_fee,
                memo: zeroize::Zeroizing::new(self.send_memo.trim().to_string()),
                retry_txid: None,
            },
            ctx.clone(),
        );
        self.send_busy = self.vault_ui.busy();
        self.send_confirm = false;
        if !self.send_busy {
            if let Some(error) = &self.vault_ui.error {
                self.toasts.error(ctx, error);
            }
        }
    }

    pub fn retry_withheld(&mut self, txid: &str, ctx: &egui::Context) {
        let Some(node) = self.node.clone() else {
            return;
        };
        if self.vault_ui.busy() || self.wallet_sync_error.is_some() {
            return;
        }
        self.vault_ui.start_payment(
            self.wallet.clone(),
            self.wallet_paused.clone(),
            crate::vault_ui::PaymentRequest {
                node,
                to: Default::default(),
                amount: 0,
                fee: 0,
                memo: Default::default(),
                retry_txid: Some(txid.to_owned()),
            },
            ctx.clone(),
        );
        self.retry_payment = None;
    }

    fn payment_feedback(&mut self, result: Result<String, String>, ctx: &egui::Context) {
        self.send_busy = false;
        match result {
            Ok(txid) => {
                // "Sent" was a lie by one word. The transaction has been handed
                // to the local node, not into a block, and the difference is
                // hours of confusion when it never gets there.
                self.toasts.success(
                    ctx,
                    format!("Submitted — {} · waiting for a block", short_hex(&txid)),
                );
                // A new payment goes to exactly one random peer first, so that
                // it cannot be traced back to this node. With almost no peers
                // that one hop is also the only hop, and nothing re-sends it.
                // Say so now, while the sender is still looking at the screen.
                let peers = self.status.as_ref().map(|s| s.live_peers).unwrap_or(0);
                if peers < 3 {
                    self.toasts.error(
                        ctx,
                        format!(
                            "Only {peers} peer(s) connected. Confirmation may be delayed. \
                             The pending payment is saved for retry; check Activity before creating another payment."
                        ),
                    );
                }
                self.send_to.clear();
                self.send_amount.clear();
                self.send_memo.clear();
                self.view = View::Activity;
                self.announce(ctx, "Payment submitted · waiting for a block");
                let at = ctx.screen_rect().center();
                self.celebrate(ctx, at, &[GRAD_A, PINK, CYAN, SUCCESS]);
            }
            Err(e) => self.toasts.error(ctx, e.to_string()),
        }
    }

    // ---------------------------------------------------------------- chrome --

    /// Room for the overlapping rail plus the gap before the main canvas.
    /// Where the page's content starts, measured inside the plate.
    ///
    /// The rail floats over the plate's left edge, so the reserve is simply
    /// how far the rail reaches past that edge, plus a gap. It used to be a
    /// fraction of the window, which was a different quantity that happened
    /// to look right at one size.
    fn nav_reserve_for(width: f32) -> f32 {
        let rail_right =
            crate::widgets::WINDOW_INSET + crate::widgets::RAIL_LEFT + Self::rail_width_for(width);
        let plate_left = crate::widgets::WINDOW_INSET + crate::widgets::PLATE_LEFT;
        (rail_right - plate_left + 28.0).max(24.0)
    }

    fn rail_width_for(width: f32) -> f32 {
        if width < 1100.0 {
            208.0
        } else {
            224.0
        }
    }

    /// Room at the top of the plate for the window buttons and the drag strip.
    ///
    /// This used to be macOS' own title bar. The window has no title bar now —
    /// it has a strip we draw and handle ourselves — so the clearance is the
    /// same on every platform, and it is the inset plus that strip because the
    /// plate starts inside the window.
    /// Room at the top for the window's own close/minimise/zoom buttons.
    ///
    /// The title bar is hidden but the buttons are still there, drawn by macOS
    /// over our content in the top-left corner. Nothing of ours may sit under
    /// them.
    fn title_clearance() -> f32 {
        #[cfg(target_os = "macos")]
        {
            38.0
        }
        #[cfg(not(target_os = "macos"))]
        {
            0.0
        }
    }

    #[allow(deprecated)]
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let height = ui.available_height();
        egui::Frame::none()
            .fill(glass_rail())
            // A rim, not a drop shadow.
            //
            // Half of this sheet hangs over the desktop, and a shadow of
            // near-black INK painted onto transparent pixels is a dark haze
            // with nothing behind it to soften into. On a bright wallpaper
            // that is the "black line beside the navigation". macOS already
            // casts one shadow for the whole window silhouette, this sheet
            // included, so a second one here only ever showed as an outline.
            .stroke(Stroke::new(1.0_f32, with_alpha(BORDER_HI, 70)))
            .rounding(Rounding::same(ROUND))
            .inner_margin(egui::Margin::symmetric(14.0, 18.0))
            .show(ui, |ui| {
                fill_width(ui, ui.available_width());
                // `height` is the outside of the sheet, including its margins.
                ui.set_min_height((height - 36.0).max(0.0));
                // Reserve the footer as a real rectangle. A bottom-up layout
                // sharing the navigation's space can paint over Settings when
                // the window is short; separate rectangles make that state
                // impossible.
                let inner = ui.max_rect();
                let footer_height = 122.0_f32.min(inner.height() * 0.30);
                let footer_top = (inner.bottom() - footer_height).max(inner.top());
                let nav_rect =
                    egui::Rect::from_min_max(inner.min, egui::pos2(inner.right(), footer_top));
                let footer_rect =
                    egui::Rect::from_min_max(egui::pos2(inner.left(), footer_top), inner.max);
                ui.allocate_ui_at_rect(nav_rect, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let t = crate::fx::clock(ui.ctx());
                    ui.horizontal(|ui| {
                        ui.add_space(2.0);
                        // A slow breath of light behind the mark.
                        let halo = ui.painter().add(egui::Shape::Noop);
                        let mark = logo(ui, 32.0).rect;
                        let breath = 0.55 + 0.45 * (t * 1.1).sin();
                        ui.painter().set(
                            halo,
                            crate::widgets::radial_shape(
                                mark.center(),
                                26.0 + breath * 6.0,
                                with_alpha(GRAD_A, (40.0 + breath * 50.0) as u8),
                                None,
                            ),
                        );
                        ui.add_space(9.0);
                        ui.vertical(|ui| {
                            ui.add_space(2.0);
                            let word = ui
                                .label(RichText::new("NIGHTFALL").size(17.0).color(TEXT).strong())
                                .rect;
                            // Every seven seconds a glint passes over the name.
                            let k = (t / 7.0).fract() * 7.0;
                            if k < 1.2 {
                                let x = word.left() - 20.0 + (word.width() + 40.0) * (k / 1.2);
                                radial_wash(
                                    &ui.painter().with_clip_rect(word.expand(2.0)),
                                    egui::pos2(x, word.center().y),
                                    16.0,
                                    Color32::from_white_alpha(70),
                                );
                            }
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(RichText::new("CORE WALLET").size(9.5).color(ACCENT_HI));
                                ui.label(RichText::new(WALLET_VERSION).size(9.5).color(TEXT_DIM));
                            });
                        });
                    });

                    ui.add_space(12.0);

                    // The selection is one lit tile that glides to the page
                    // chosen, painted behind the items into a reserved slot.
                    let pill_slot = ui.painter().add(egui::Shape::Noop);
                    let mut pill_at: Option<egui::Rect> = None;

                    for (view, label) in View::ALL {
                        let group = match view {
                            View::Dashboard => Some("Wallet"),
                            View::Mining => Some("Tools"),
                            View::Settings => Some("Preferences"),
                            _ => None,
                        };
                        if let Some(group) = group {
                            ui.add_space(6.0);
                            ui.label(RichText::new(group).size(11.5).color(TEXT_DIM));
                            ui.add_space(2.0);
                        }
                        let selected = self.view == view;
                        let w = ui.available_width();
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(w, 32.0), egui::Sense::click());
                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                true,
                                selected,
                                label,
                            )
                        });

                        if selected {
                            pill_at = Some(rect);
                        } else if resp.hovered() {
                            ui.painter().rect(
                                rect,
                                Rounding::same(ROUND_SM),
                                glass_hover(),
                                Stroke::NONE,
                            );
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }

                        let fg = if selected { TEXT } else { TEXT_DIM };
                        let lift = crate::fx::spring(
                            ui.ctx(),
                            egui::Id::new(("nav-item", view as u8)),
                            if resp.hovered() {
                                1.0
                            } else if selected {
                                0.35
                            } else {
                                0.0
                            },
                        );
                        // Icons keep moving while lit; ask for the frames.
                        if lift > 0.05 && crate::fx::motion() {
                            ui.ctx().request_repaint_after(Duration::from_millis(33));
                        }
                        let busy = view == View::Mining && self.is_mining();
                        nav_icon(
                            ui.painter(),
                            view,
                            egui::pos2(rect.min.x + 15.0, rect.center().y - 11.0),
                            fg,
                            lift,
                            t,
                            busy,
                        );
                        let galley = ui.painter().layout_no_wrap(
                            label.to_string(),
                            egui::FontId::proportional(14.0),
                            fg,
                        );
                        ui.painter().galley(
                            egui::pos2(
                                rect.min.x + 46.0 + lift * 3.0,
                                rect.center().y - galley.size().y / 2.0,
                            ),
                            galley,
                            fg,
                        );
                        // Mining is running: three little bars dance beside it.
                        if busy {
                            for n in 0..3 {
                                let h = 4.0
                                    + 8.0
                                        * (0.5
                                            + 0.5 * (t * (5.0 + n as f32) + n as f32 * 1.7).sin());
                                let x = rect.right() - 22.0 + n as f32 * 5.0;
                                let bar = egui::Rect::from_min_max(
                                    egui::pos2(x, rect.center().y + 6.0 - h),
                                    egui::pos2(x + 3.0, rect.center().y + 6.0),
                                );
                                ui.painter().rect_filled(
                                    bar,
                                    Rounding::same(1.5),
                                    brand_gradient(n as f32 / 2.0),
                                );
                            }
                            if crate::fx::motion() {
                                ui.ctx().request_repaint_after(Duration::from_millis(40));
                            }
                        }

                        if resp.has_focus() {
                            ui.painter().rect_stroke(
                                rect,
                                Rounding::same(ROUND_SM),
                                Stroke::new(2.0_f32, ACCENT_HI),
                            );
                        }
                        if resp.clicked() {
                            self.view = view;
                            self.reveal_seed = false;
                            self.reveal_mnemonic = false;
                            self.reveal_view_key = false;
                        }
                    }
                    // A few stars in the quiet stretch of the rail below the pages.
                    {
                        let top = ui.cursor().top() + 18.0;
                        let bottom = footer_top - 12.0;
                        if bottom - top > 30.0 {
                            let w = ui.max_rect().width();
                            let left = ui.max_rect().left();
                            for i in 0..14_u32 {
                                let h = i.wrapping_mul(2_654_435_761).rotate_left(5) ^ 0x68e3_1da4;
                                let x = left + 8.0 + (w - 16.0) * ((h & 0xFFFF) as f32 / 65535.0);
                                let y =
                                    top + (bottom - top) * (((h >> 16) & 0xFFFF) as f32 / 65535.0);
                                let tw = 0.5
                                    + 0.5 * (t * (0.7 + (h & 7) as f32 * 0.12) + i as f32).sin();
                                ui.painter().circle_filled(
                                    egui::pos2(x, y),
                                    0.6 + ((h >> 9) & 3) as f32 * 0.3,
                                    Color32::from_white_alpha((20.0 + tw * 70.0) as u8),
                                );
                            }
                            if crate::fx::motion() {
                                ui.ctx().request_repaint_after(Duration::from_millis(80));
                            }
                        }
                    }
                    if let Some(at) = pill_at {
                        let ctx = ui.ctx().clone();
                        let y = crate::fx::spring(&ctx, egui::Id::new("nav-pill-y"), at.top());
                        // Liquid: while it travels the tile stretches out
                        // behind itself, then pulls back to its own size.
                        let prev_id = egui::Id::new("nav-pill-prev");
                        let prev = ctx.data(|d| d.get_temp::<f32>(prev_id)).unwrap_or(y);
                        ctx.data_mut(|d| d.insert_temp(prev_id, y));
                        let moved = y - prev;
                        let stretch = (moved.abs() * 1.6).min(18.0);
                        let (top, bottom) = if moved > 0.0 {
                            (y - stretch, y + at.height())
                        } else {
                            (y, y + at.height() + stretch)
                        };
                        let pill = egui::Rect::from_min_max(
                            egui::pos2(at.left(), top),
                            egui::pos2(at.right(), bottom),
                        );
                        let settled = 1.0 - (moved.abs() / 6.0).min(1.0);
                        let bar = egui::Rect::from_center_size(
                            egui::pos2(pill.left() + 4.0, pill.center().y),
                            egui::vec2(3.0, (pill.height() * 0.52).max(10.0)),
                        );
                        ui.painter().set(
                            pill_slot,
                            egui::Shape::Vec(vec![
                                egui::Shape::Rect(
                                    egui::epaint::Shadow {
                                        offset: egui::vec2(0.0, 4.0),
                                        blur: 12.0,
                                        spread: -2.0,
                                        color: with_alpha(INK, 110),
                                    }
                                    .as_shape(pill, Rounding::same(ROUND_SM)),
                                ),
                                egui::Shape::rect_filled(
                                    pill,
                                    Rounding::same(ROUND_SM),
                                    glass_inner(),
                                ),
                                crate::widgets::gradient_shape(
                                    bar,
                                    1.5,
                                    egui::vec2(0.0, 1.0),
                                    |k| with_alpha(brand_gradient(k), (settled * 255.0) as u8),
                                ),
                            ]),
                        );
                    }
                });

                // Foot of the rail: which network, and whether the supply adds up.
                //
                // This was a filled, rounded box sitting inside a rail that has
                // no other boxes in it, so it read as a widget someone had
                // dropped there — and the network badge floated above it,
                // unrelated to the thing it belongs with. Now it is one quiet
                // block: a rule, the network, the supply state. No fill, because
                // the rail is flat.
                //
                // The formula moved into the hover. It explains the line above
                // it rather than reporting anything, and at 9.5px under a status
                // it competed with the status for the same glance.
                ui.allocate_ui_at_rect(footer_rect, |ui| {
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                        let loading = self.status.as_ref().map(|s| s.loading).unwrap_or(false);
                        let supply_ok = self.status.as_ref().map(|s| s.supply_ok).unwrap_or(false);

                        // Colour follows the truth. While the chain loads nothing
                        // has been checked yet, and the old code passed ok = true
                        // for that case — a green dot and green lettering next to
                        // the word "loading". Green here means the sum was
                        // recomputed and balanced. Until it has been, this is dim.
                        let (label, colour) = if self.status.is_none() {
                            ("Waiting for node", TEXT_DIM)
                        } else if loading {
                            ("Checking supply…", TEXT_DIM)
                        } else if supply_ok {
                            ("Supply verified", SUCCESS)
                        } else {
                            ("Supply not verified", DANGER)
                        };

                        ui.add_space(2.0);
                        let resp = ui
                            .horizontal(|ui| {
                                dot(ui, colour, loading);
                                ui.add_space(6.0);
                                ui.label(RichText::new(label).size(11.5).color(colour))
                            })
                            .inner;
                        resp.on_hover_text(
                        "Σ UTXO − Σ excess = (minted − burned)·G\n\nEvery node recomputes this \
                         over the whole UTXO set and refuses a block that breaks it. One coin \
                         minted out of nowhere and the equation stops balancing.",
                    );

                        ui.add_space(9.0);
                        ui.horizontal(|ui| {
                            let net = self.network.as_str();
                            let color = match self.network {
                                NetworkId::Mainnet => SUCCESS,
                                NetworkId::Testnet => WARN,
                                NetworkId::Devnet => ACCENT_HI,
                            };
                            badge(ui, &net.to_uppercase(), color);
                            ui.label(
                                RichText::new(format!(
                                    "protocol v{}",
                                    nightfall_types::PROTOCOL_VERSION
                                ))
                                .size(10.0)
                                .color(TEXT_FAINT),
                            );
                        });

                        ui.add_space(12.0);
                    });
                });
            });
    }

    fn float_sidebar(&mut self, ctx: &egui::Context) {
        // The rail deliberately stands outside the plate, so it is placed
        // against the window rather than against the gutter-trimmed page.
        let work = ctx.screen_rect();
        // The rail is a floating sheet in the reference composition. Keep a
        // generous breathing space above and below it so it never becomes a
        // full-height strip, even when the window is maximised.
        let edge = (work.height() * 0.10).clamp(40.0, 120.0);
        let top = edge + Self::title_clearance();
        let bottom = edge;
        // Keep the rail near the left edge while retaining a small breathing
        // line at every size. The content axis is reserved independently, so
        // moving this sheet never compresses the page cards.
        // Far enough from the window's own edge that the rail's shadow can
        // finish before it. At 24 points a 28-point blur was cut off by the
        // frame, and a clipped shadow ends on its darkest values — a dark
        // seam down the left side, and an alpha edge macOS then built its own
        // window shadow from.
        let left = crate::widgets::WINDOW_INSET + crate::widgets::RAIL_LEFT;
        let rail_width = Self::rail_width_for(work.width());
        let pos = egui::pos2(work.left() + left, work.top() + top);
        let height = (work.height() - top - bottom).max(240.0);
        egui::Area::new(egui::Id::new("nightfall-nav"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_min_size(Vec2::new(rail_width, height));
                ui.set_max_size(Vec2::new(rail_width, height));
                self.sidebar(ui);
            });
    }

    fn topbar(&mut self, ctx: &egui::Context) {
        let reserve = Self::nav_reserve_for(ctx.available_rect().width());
        egui::TopBottomPanel::top("top")
            .exact_height(94.0 + Self::title_clearance())
            .show_separator_line(false)
            .frame(
                egui::Frame::none()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(egui::Margin {
                        left: reserve,
                        right: 24.0,
                        top: Self::title_clearance(),
                        bottom: 8.0,
                    }),
            )
            .show(ctx, |ui| {
                let bar = ui.spacing().scroll.allocated_width();
                let width = (ui.available_width() - bar).max(0.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(width, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        fill_width(ui, width);
                        egui::Frame::none()
                            .fill(glass_surface())
                            .stroke(Stroke::NONE)
                            .rounding(Rounding::same(ROUND))
                            .inner_margin(egui::Margin::symmetric(22.0, 12.0))
                            .show(ui, |ui| {
                                fill_width(ui, (width - 44.0).max(0.0));
                                ui.horizontal_centered(|ui| {
                                    let title = View::ALL
                                        .iter()
                                        .find(|(v, _)| *v == self.view)
                                        .map(|(_, l)| *l)
                                        .unwrap_or("");
                                    let detail_width = (ui.available_width() - 255.0).max(220.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(detail_width, 54.0),
                                        egui::Layout::top_down(egui::Align::LEFT),
                                        |ui| {
                                            ui.set_width(detail_width);
                                            ui.add_space(-4.0);
                                            ui.label(RichText::new(title).size(28.0).strong());
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(views::page_description(
                                                        self.view,
                                                    ))
                                                    .size(13.0)
                                                    .color(TEXT_DIM),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(views::page_description(self.view));
                                        },
                                    );

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let loading = self
                                                .status
                                                .as_ref()
                                                .map(|s| s.loading)
                                                .unwrap_or(false);
                                            if self.vault_ui.custody == Custody::Unlocked
                            && ghost_button(ui, "Lock wallet")
                                .on_hover_text("Lock immediately · ⌘L on macOS, Ctrl+L elsewhere")
                                .clicked()
                        {
                            self.request_vault(crate::vault_ui::Action::Lock, ctx);
                        }
                                            ui.add_space(4.0);

                                            // Chain height + sync indicator
                                            let syncing = loading
                                                || self.status.as_ref().is_some_and(|s| {
                                                    s.blocks_behind > 0
                                                        || s.reorg_in_flight
                                                        || self
                                                            .wallet
                                                            .lock()
                                                            .map(|w| w.scanned_to() != s.tip_height)
                                                            .unwrap_or(true)
                                                });
                                            let blocks =
                                                self.status.as_ref().map(|s| s.blocks).unwrap_or(0);
                                            ui.horizontal(|ui| {
                                                dot(
                                                    ui,
                                                    if self.status_error.is_some() {
                                                        DANGER
                                                    } else if self.status.is_none() || syncing {
                                                        TEXT_DIM
                                                    } else if IS_DEV_BUILD {
                                                        ACCENT_HI
                                                    } else {
                                                        SUCCESS
                                                    },
                                                    false,
                                                );
                                                ui.add_space(2.0);
                                                ui.label(
                                                    RichText::new(if self.status.is_none() {
                                                        "Node starting".into()
                                                    } else if IS_DEV_BUILD && !IS_DEV_MAINNET {
                                                        format!(
                                                            "Local · {} blocks",
                                                            format_int(blocks)
                                                        )
                                                    } else {
                                                        format!("{} blocks", format_int(blocks))
                                                    })
                                                    .size(12.5)
                                                    .color(TEXT_DIM),
                                                );
                                            });
                                        },
                                    );
                                });
                            });
                    },
                );
            });
    }
}

impl eframe::App for App {
    /// Clear to nothing, so the desktop shows through outside the plate.
    ///
    /// This is what kept the window a rectangle. `with_transparent(true)` only
    /// asks for a surface with an alpha channel; what is *written* into that
    /// channel every frame is this. eframe's default is `rgba(12, 12, 12, 180)`
    /// — a dark grey at seventy percent — so the whole window was flooded with
    /// it and the rounded plate sat inside a visible dark box. The rounded
    /// corners, the shadow and the rail's overhang were all being drawn
    /// correctly the whole time, onto an opaque background.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        apply(ctx);
        // The screenshot walk photographs each page a few frames after asking
        // for it; nothing may still be on its way in when the shutter fires.
        crate::fx::set_reduce_motion(self.reduce_motion || self.shots.is_some());
        paint_room(ctx);
        // Before any early return below: a screen that cannot be moved or
        // closed is a trap, and the lock screen and onboarding are screens.

        // Claims the margin so every panel below lands on the plate rather
        // than on the window. Without it the lock screen's header hung out
        // past the rounded corner.
        crate::widgets::place_window_buttons(ctx);
        crate::widgets::plate_gutters(ctx);
        // Out of sight is *observed*, never remembered.
        //
        // This was a remembered flag, set when the window was minimised and
        // cleared only by the menu-bar item's Show. Restore it from the Dock
        // instead — which is the way the operating system offers, and the one
        // an owner reaches for — and nothing cleared it. `observe_activity`
        // begins with `if !focused || hidden { self.clear_fields() }`, so a
        // stale flag wiped the password field on every single frame: the
        // wallet came back and could not be typed into, as fast as anyone
        // could type. Asking the window each frame makes the whole question of
        // who resets it disappear.
        self.window_hidden = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        if let Some(error) = &self.wallet_load_error {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::none()
                        .fill(Color32::TRANSPARENT)
                        .inner_margin(egui::Margin::same(28.0)),
                )
                .show(ctx, |ui| wallet_load_error_panel(ui, error));
            return;
        }
        self.handle_tray(ctx);
        if self.vault_gate(ctx) {
            return;
        }
        if self.vault_ui.custody == Custody::Unlocked
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::L))
        {
            self.request_vault(crate::vault_ui::Action::Lock, ctx);
            return;
        }
        self.poll_status();
        self.finish_legacy_pruned_recovery(ctx);
        self.drain_sync_signal(ctx);
        let released = RELEASED_SENDS.load(Ordering::SeqCst);
        if released != self.observed_released {
            let n = released.saturating_sub(self.observed_released);
            self.observed_released = released;
            if n > 0 {
                self.toasts.info(
                    ctx,
                    &if n == 1 {
                        "A pending payment can never confirm on the current chain (its coins \
                         were spent elsewhere or no longer exist). It was removed and its \
                         remaining coins are spendable again."
                            .to_string()
                    } else {
                        format!(
                            "{n} pending payments can never confirm on the current chain. \
                             They were removed and their remaining coins are spendable again."
                        )
                    },
                );
            }
        }
        if self
            .shots
            .as_ref()
            .is_some_and(|shots| shots.capturing_startup())
        {
            let used = self.scan_wait_panel(ctx);
            if let Some(shots) = self.shots.as_mut() {
                shots.note(crate::ui_shots::Area {
                    viewport: used,
                    content: 0.0,
                    offset: 0.0,
                });
            }
            crate::ui_shots::step(self, ctx);
            return;
        }
        if self.startup_gate(Instant::now()) {
            self.scan_wait_panel(ctx);
            return;
        }
        let access = self.wallet_scan_access.clone();
        let Ok(_frame_access) = access.lock() else {
            return;
        };
        if self.view != View::Settings || self.window_hidden || !ctx.input(|i| i.raw.focused) {
            self.recovery_studio.clear();
        }
        self.note_incoming(ctx);

        // Keep the UI live for hashrate, tray clicks, and sync animation.
        ctx.request_repaint_after(Duration::from_millis(500));

        if self.onboarding.is_some() && self.shots.is_none() {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::none()
                        .fill(Color32::TRANSPARENT)
                        .inner_margin(egui::Margin::same(28.0)),
                )
                .show(ctx, |ui| {
                    screen_header(
                        ui,
                        &self.network.to_string(),
                        &[
                            (
                                "Nothing is written until your words are confirmed",
                                TEXT_FAINT,
                            ),
                            (WALLET_VERSION, TEXT_FAINT),
                        ],
                    );
                    ui.add_space(GAP_LG);
                    // Onboarding is the one full-window screen that never had a
                    // scroll area, and it is also the tallest: on a 812-point
                    // window the restore card ran past the bottom edge, so
                    // "Save encrypted wallet" sat on the last visible line and
                    // "Cancel setup" was simply not reachable. A person setting
                    // up a wallet could not back out of it.
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .show(ui, |ui| views::onboarding(self, ui, ctx));
                });
            self.toasts.show(ctx);
            return;
        }

        self.shortcuts(ctx);
        self.float_sidebar(ctx);
        self.topbar(ctx);
        // The toolbar's lock must conceal page data in this same frame.
        if self.vault_ui.busy() || self.vault_ui.needs_lock() {
            ctx.request_repaint();
            return;
        }
        if self.page_since.0 != self.view {
            self.page_since = (self.view, ctx.input(|i| i.time));
        }
        let arrive = crate::fx::ease_since(ctx, self.page_since.1, 0.42);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(egui::Margin {
                        left: Self::nav_reserve_for(ctx.available_rect().width()),
                        right: 24.0,
                        top: 16.0,
                        bottom: 28.0,
                    }),
            )
            .show(ctx, |ui| {
                let forced = self.shots.as_ref().and_then(|s| s.offset());
                let mut area = egui::ScrollArea::vertical()
                    .id_salt(("page-scroll", self.view as u8))
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible);
                if let Some(offset) = forced {
                    area = area.vertical_scroll_offset(offset);
                }
                let drawn = area.show(ui, |ui| {
                    // A new page rises a few points into place as it fades in.
                    if arrive < 1.0 {
                        ui.set_opacity(arrive);
                        ui.add_space((1.0 - arrive) * 26.0);
                    }
                    page_column(ui, self.view.content_max_width(), |ui| {
                        let banner_w = ui.available_width();

                        // A development build looking at real money says so, on every
                        // page, in the colour reserved for things that cannot be
                        // undone. It is not a toast and it does not dismiss: the risk
                        // lasts as long as the build does.
                        if IS_DEV_MAINNET {
                            egui::Frame::none()
                                .fill(glass_alert(DANGER))
                                .stroke(Stroke::NONE)
                                .rounding(Rounding::same(ROUND))
                                .inner_margin(egui::Margin::symmetric(16.0, 12.0))
                                .show(ui, |ui| {
                                    fill_width(ui, (banner_w - 28.0).max(0.0));
                                    ui.label(
                                        RichText::new(format!(
                                        "Development build {WALLET_VERSION} on mainnet, using your \
                                         real wallet directory. Once it saves, the released 0.9.5 \
                                         app can no longer read this wallet — an encrypted backup \
                                         is the only way back. Never run both at once.",
                                    ))
                                        .color(DANGER)
                                        .size(12.5),
                                    );
                                });
                            ui.add_space(GAP_SM);
                        }

                        if let Some(err) = self.status_error.clone() {
                            egui::Frame::none()
                                .fill(glass_alert(DANGER))
                                .stroke(Stroke::NONE)
                                .rounding(Rounding::same(ROUND))
                                .inner_margin(egui::Margin::same(14.0))
                                .show(ui, |ui| {
                                    fill_width(ui, (banner_w - 24.0).max(0.0));
                                    ui.label(
                                        RichText::new(format!("Node error: {err}")).color(DANGER),
                                    );

                                    if self.legacy_pruned_required {
                                        ui.add_space(10.0);

                                        ui.label(
                                            "This pruned chain cannot be migrated safely. Core can back up its chain state and start a verified resync. Wallet keys and history are preserved."
                                        );

                                        if self.legacy_pruned_busy {
                                            ui.spinner();
                                            ui.label("Creating verified genesis and backup…");
                                        } else if self.legacy_pruned_confirm {
                                            ui.label(
                                                RichText::new(
                                                    "The original chain will be backed up; it will not be deleted. Continue?"
                                                ).color(WARN)
                                            );

                                            ui.horizontal(|ui| {
                                                if primary_button(
                                                    ui,
                                                    "Back up chain and resync",
                                                    true
                                                ).clicked() {
                                                    self.recover_legacy_pruned(ctx);
                                                }

                                                if ghost_button(ui, "Cancel").clicked() {
                                                    self.legacy_pruned_confirm = false;
                                                }
                                            });
                                        } else if ghost_button(
                                            ui,
                                            "Recover legacy pruned chain (keep wallet)"
                                        ).clicked() {
                                            self.legacy_pruned_confirm = true;
                                        }
                                    }
                                });
                            ui.add_space(12.0);
                        }

                        fill_width(ui, ui.available_width());
                        views::page_intro(self.view, ui);
                        match self.view {
                            View::Dashboard => views::dashboard(self, ui),
                            View::Send => views::send(self, ui, ctx),
                            View::Receive => views::receive(self, ui, ctx),
                            View::Activity => views::activity(self, ui),
                            View::Mining => views::mining(self, ui),
                            View::Network => views::network(self, ui, ctx),
                            View::Settings => views::settings(self, ui, ctx),
                        }
                    });
                });
                if let Some(shots) = self.shots.as_mut() {
                    shots.note(crate::ui_shots::Area {
                        viewport: drawn.inner_rect,
                        content: drawn.content_size.y,
                        offset: drawn.state.offset.y,
                    });
                }
            });

        if self
            .shots
            .as_ref()
            .is_some_and(|shots| shots.capturing_reward())
        {
            self.rewards.preview(ctx.input(|input| input.time));
        }
        if let Some((amount, count)) = self.rewards.show(
            ctx,
            self.reward_sound,
            self.send_confirm || self.retry_payment.is_some(),
            94.0 + Self::title_clearance(),
        ) {
            self.block_found_at = Some(ctx.input(|i| i.time));
            let what = if count == 1 {
                "Block found".to_string()
            } else {
                format!("{count} blocks found")
            };
            self.announce(
                ctx,
                format!("{what}  {}", crate::reward::compact_amount(amount)),
            );
            let corner = ctx.screen_rect().right_top() + Vec2::new(-160.0, 150.0);
            self.celebrate(ctx, corner, &[GRAD_A, PINK, WARN, CYAN]);
        }
        self.island(ctx);
        self.palette_window(ctx);
        self.toasts.show(ctx);
        self.confetti.show(ctx);
        crate::ui_shots::step(self, ctx);
    }
}

impl App {
    /// ⌘1…⌘7 open the pages in sidebar order; ⌘K opens the palette.
    fn shortcuts(&mut self, ctx: &egui::Context) {
        let keys = [
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
            egui::Key::Num6,
            egui::Key::Num7,
        ];
        for (index, key) in keys.into_iter().enumerate() {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, key)) {
                self.go(View::ALL[index].0);
            }
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K)) {
            self.palette = if self.palette.is_some() {
                None
            } else {
                Some(String::new())
            };
            self.palette_pick = 0;
        }
    }

    /// Navigate, closing anything a page left revealed — the same as a click
    /// in the sidebar.
    fn go(&mut self, view: View) {
        self.view = view;
        self.reveal_seed = false;
        self.reveal_mnemonic = false;
        self.reveal_view_key = false;
    }

    /// The black pill at the top of the window.
    fn island(&mut self, ctx: &egui::Context) {
        if Self::title_clearance() <= 0.0 {
            return;
        }
        let (text, colour) = match &self.status {
            None => ("Node starting".to_string(), TEXT_DIM),
            Some(s) if s.loading => ("Loading the chain".to_string(), WARN),
            Some(s) if s.live_peers == 0 => {
                (format!("No peers · block {}", format_int(s.blocks)), WARN)
            }
            Some(s) if s.blocks_behind > 0 || s.sync_hold != nightfall_node::SyncHold::Synced => (
                format!("Syncing · block {}", format_int(s.blocks)),
                ACCENT_HI,
            ),
            Some(s) => (
                format!(
                    "Synced · block {} · {} peers",
                    format_int(s.blocks),
                    s.live_peers
                ),
                SUCCESS,
            ),
        };
        let plate = crate::widgets::window_plate(ctx);
        let centre = egui::pos2(plate.center().x, plate.top() + 19.0);
        let news = self.island_news.as_ref().map(|(t, at)| (t.as_str(), *at));
        crate::fx::island(ctx, centre, &text, colour, news);
    }

    /// ⌘K: go anywhere, do the common things, by typing.
    fn palette_window(&mut self, ctx: &egui::Context) {
        let Some(mut query) = self.palette.take() else {
            return;
        };
        let mining = self.is_mining();
        let mut actions: Vec<(String, u8)> = View::ALL
            .iter()
            .enumerate()
            .map(|(i, (_, label))| (format!("Go to {label}"), i as u8))
            .collect();
        actions.push((
            if mining {
                "Stop mining".into()
            } else {
                "Start mining".into()
            },
            100,
        ));
        actions.push(("Lock wallet".into(), 101));
        actions.push((
            if self.reduce_motion {
                "Turn animations back on".into()
            } else {
                "Reduce motion".into()
            },
            102,
        ));
        let needle = query.to_lowercase();
        let shown: Vec<(String, u8)> = actions
            .into_iter()
            .filter(|(label, _)| needle.is_empty() || label.to_lowercase().contains(&needle))
            .collect();
        self.palette_pick = self.palette_pick.min(shown.len().saturating_sub(1));

        let (up, down, enter, escape) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if up {
            self.palette_pick = self.palette_pick.saturating_sub(1);
        }
        if down && self.palette_pick + 1 < shown.len() {
            self.palette_pick += 1;
        }
        let mut chosen = enter
            .then(|| shown.get(self.palette_pick).map(|a| a.1))
            .flatten();
        let mut close = escape;

        let plate = crate::widgets::window_plate(ctx);
        egui::Area::new(egui::Id::new("palette"))
            .fixed_pos(egui::pos2(plate.center().x - 270.0, plate.top() + 110.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(tint(SURFACE, GRAD_A, 0.05))
                    .stroke(Stroke::new(1.0_f32, with_alpha(BORDER_HI, 90)))
                    .rounding(Rounding::same(ROUND_SM + 4.0))
                    .inner_margin(egui::Margin::same(10.0))
                    .shadow(egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 24.0),
                        blur: 60.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(170),
                    })
                    .show(ui, |ui| {
                        ui.set_width(520.0);
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut query)
                                .id_salt("palette-query")
                                .hint_text(RichText::new("Go to, or do…").color(TEXT_FAINT))
                                .font(egui::FontId::proportional(17.0))
                                .frame(false)
                                .desired_width(500.0)
                                .margin(egui::Margin::symmetric(10.0, 10.0)),
                        );
                        edit.request_focus();
                        ui.add_space(6.0);
                        for (index, (label, code)) in shown.iter().enumerate() {
                            let (rect, resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 36.0),
                                egui::Sense::click(),
                            );
                            if resp.hovered() {
                                self.palette_pick = index;
                            }
                            if index == self.palette_pick {
                                crate::widgets::gradient_rect(
                                    ui.painter(),
                                    rect,
                                    10.0,
                                    Vec2::new(1.0, 0.0),
                                    |t| hero_gradient(t * 0.5),
                                );
                            }
                            ui.painter().text(
                                rect.left_center() + Vec2::new(14.0, 0.0),
                                egui::Align2::LEFT_CENTER,
                                label,
                                egui::FontId::proportional(14.0),
                                if index == self.palette_pick {
                                    Color32::WHITE
                                } else {
                                    TEXT_DIM
                                },
                            );
                            if *code < 7 {
                                ui.painter().text(
                                    rect.right_center() - Vec2::new(14.0, 0.0),
                                    egui::Align2::RIGHT_CENTER,
                                    if cfg!(target_os = "macos") {
                                        format!("⌘{}", code + 1)
                                    } else {
                                        format!("Ctrl+{}", code + 1)
                                    },
                                    egui::FontId::proportional(12.0),
                                    TEXT_FAINT,
                                );
                            }
                            if resp.clicked() {
                                chosen = Some(*code);
                            }
                        }
                        if shown.is_empty() {
                            ui.label(RichText::new("Nothing matches.").color(TEXT_FAINT));
                        }
                    });
            });
        if let Some(code) = chosen {
            close = true;
            match code {
                0..=6 => self.go(View::ALL[code as usize].0),
                100 => self.set_mining(!mining),
                101 => self.request_vault(crate::vault_ui::Action::Lock, ctx),
                102 => self.set_reduce_motion(!self.reduce_motion),
                _ => {}
            }
        }
        if !close {
            self.palette = Some(query);
        }
    }
}

fn wallet_load_error_panel(ui: &mut egui::Ui, error: &str) {
    titled_card(ui, "WALLET FILES PRESERVED", |ui| {
        ui.heading("Wallet could not be opened");
        ui.add_space(16.0);
        ui.colored_label(DANGER, error);
        ui.add_space(16.0);
        ui.label("No replacement wallet was created. Keep the original wallet files and resolve this error before restarting.");
        ui.add_space(8.0);
        ui.label("Do not delete a vault directory to bypass this protection. Use a compatible build and preserve the original files for recovery.");
    });
}

impl App {
    fn scan_wait_panel(&mut self, ctx: &egui::Context) -> egui::Rect {
        ctx.request_repaint_after(Duration::from_millis(100));
        // Do not read wallet/node state here: the scanner may own both locks.
        // Conceal any previously revealed secrets while displaying progress.
        self.reveal_seed = false;
        self.reveal_mnemonic = false;
        self.reveal_view_key = false;
        self.recovery_studio.clear();
        let status = self.status.clone();
        let scanned = self
            .wallet
            .try_lock()
            .ok()
            .map(|wallet| wallet.scanned_to());
        let can_view_connection = self.wallet_scan_access.try_lock().is_ok();
        // A node held on a fork it will not follow never satisfies the gate
        // below. Say so, and offer the fix, instead of spinning for ever.
        let stalled_for = match &status {
            Some(s) if s.stalled_on_fork && !s.reorg_in_flight => Some(
                self.fork_stall_since
                    .get_or_insert_with(Instant::now)
                    .elapsed(),
            ),
            _ => {
                self.fork_stall_since = None;
                None
            }
        };
        let dead_branch: Option<Option<u64>> = match status.as_ref().map(|s| s.sync_hold) {
            Some(nightfall_node::SyncHold::DeadBranch { gap }) => Some(Some(gap)),
            _ if stalled_for.is_some_and(|d| d >= Duration::from_secs(180)) => Some(None),
            _ => None,
        };
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::TRANSPARENT).inner_margin(egui::Margin::same(24.0)))
            .show(ctx, |ui| {
                ui.add_space((ui.available_height() * 0.12).min(100.0));
                narrow_column(ui, 640.0, |ui| {
                    titled_card(ui, "NIGHTFALL · GETTING READY", |ui| {
                        ui.vertical_centered(|ui| {
                            logo(ui, 64.0);
                            ui.add_space(20.0);
                            ui.label(RichText::new("Your wallet is catching up").size(26.0).color(TEXT));
                            ui.add_space(10.0);
                            ui.label(RichText::new("Everything happens automatically. Your wallet opens when the blockchain and your balance agree.").color(TEXT_DIM));
                            ui.add_space(24.0);
                            ui.spinner();
                            ui.add_space(12.0);
                        });
                        let (phase, current, total) = match &status {
                            Some(s) if s.loading => ("Verifying saved blocks", s.blocks, s.loading_total),
                            Some(s) if dead_branch.is_some() => ("This node cannot follow the network's chain", s.tip_height, 0),
                            Some(s) if s.reorg_in_flight || s.stalled_on_fork => ("Checking the current chain", s.tip_height, s.best_peer_height),
                            Some(s) if s.live_peers == 0 && self.network != NetworkId::Devnet => ("Connecting to the network", s.tip_height, 0),
                            Some(s) if s.blocks_behind > 0 => ("Downloading missing blocks", s.tip_height, s.best_peer_height),
                            Some(s) => ("Checking your wallet history", scanned.unwrap_or(0), s.tip_height),
                            None => ("Starting the node", 0, 0),
                        };
                        ui.label(RichText::new(phase).size(16.0).color(TEXT));
                        if let Some(gap) = dead_branch {
                            ui.add_space(10.0);
                            crate::views::dead_branch_notice(self, ui, gap);
                        } else if total > 0 {
                            let progress = (current as f64 / total as f64).clamp(0.0, 1.0) as f32;
                            ui.add(egui::ProgressBar::new(progress).fill(ACCENT).desired_width(ui.available_width())
                                .text(format!("{} / {} blocks", format_int(current), format_int(total))));
                        } else {
                            ui.label(RichText::new("Waiting for a verified chain update…").color(TEXT_DIM));
                        }
                        ui.add_space(18.0);
                        if let Some(s) = &status {
                            ui.label(RichText::new(format!("{} connected peers  ·  {}", s.live_peers, self.network)).size(12.0).color(TEXT_FAINT));
                        }
                        let offered = self.fast_start_offered(status.as_ref());
                        self.fast_start_panel(ui, ctx, offered);
                        self.startup_address_row(ui, ctx);
                        ui.add_space(20.0);
                        ui.horizontal_wrapped(|ui| {
                            if self.vault_ui.custody == Custody::Unlocked && ghost_button(ui, "Lock wallet").clicked() {
                                self.request_vault(crate::vault_ui::Action::Lock, ctx);
                            }
                            if ui.add_enabled(can_view_connection, egui::Button::new("Connection details")).clicked() {
                                self.startup_connection_view = true;
                                self.view = View::Network;
                            }
                        });
                    });
                });
                ui.min_rect()
            }).inner
    }

    /// Whether the waiting screen should offer a fast start right now.
    pub fn fast_start_offered(&self, status: Option<&StatusSnap>) -> bool {
        self.fast_start_allowed
            && status.is_some_and(|s| {
                !s.loading && fast_start_worthwhile(s.tip_height, s.best_peer_height)
            })
    }

    /// The fast-start part of the waiting screen: the offer, or how far a
    /// running one has got. Draws nothing when there is nothing to say.
    ///
    /// `offered` is [`Self::fast_start_offered`] for the current status. It
    /// decides whether the offer and the retry button are shown; a fast start
    /// that is already running is shown either way.
    pub fn fast_start_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, offered: bool) {
        let state = self
            .fast_start
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        if state == FastStart::Idle && !offered {
            return;
        }
        ui.add_space(16.0);
        divider(ui);
        match state {
            FastStart::Idle => {
                ui.label(RichText::new("Fast start").size(15.0).color(TEXT));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Download the whole chain as one large file from GitHub instead of \
                         fetching it block by block. This computer checks the file before using \
                         it. Usually minutes instead of hours. GitHub sees your internet \
                         address, as it did when you downloaded this app.",
                    )
                    .size(12.5)
                    .color(TEXT_DIM),
                );
                ui.add_space(10.0);
                if primary_button(ui, "  Fast start  ", true).clicked() {
                    self.start_fast_start(ctx);
                }
            }
            FastStart::Asking => {
                ui.label(
                    RichText::new("Fast start: looking up the current chain file…").color(TEXT),
                );
            }
            FastStart::Downloading { done, total } => {
                ui.label(RichText::new("Fast start: downloading the chain").color(TEXT));
                ui.add_space(6.0);
                let progress = if total > 0 {
                    (done as f64 / total as f64).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                ui.add(
                    egui::ProgressBar::new(progress)
                        .fill(ACCENT)
                        .desired_width(ui.available_width())
                        .text(format!(
                            "{} / {} MB",
                            format_int(done / 1_000_000),
                            format_int(total / 1_000_000)
                        )),
                );
                ui.add_space(8.0);
                if ghost_button(ui, "Stop download").clicked() {
                    self.cancel_fast_start();
                }
            }
            FastStart::Checking { done, total } => {
                ui.label(RichText::new("Fast start: checking the downloaded blocks").color(TEXT));
                ui.add_space(6.0);
                let progress = if total > 0 {
                    (done as f64 / total as f64).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                ui.add(
                    egui::ProgressBar::new(progress)
                        .fill(ACCENT)
                        .desired_width(ui.available_width())
                        .text(format!(
                            "{} / {} blocks",
                            format_int(done),
                            format_int(total)
                        )),
                );
            }
            FastStart::Done { blocks } => {
                ui.label(
                    RichText::new(format!(
                        "Fast start finished: {} blocks checked and loaded. The newest blocks \
                         now come from the network.",
                        format_int(blocks)
                    ))
                    .color(TEXT_DIM),
                );
            }
            FastStart::Failed(error) => {
                ui.colored_label(DANGER, format!("Fast start did not finish: {error}"));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Nothing was changed. The wallet keeps syncing from the network.",
                    )
                    .size(12.5)
                    .color(TEXT_DIM),
                );
                ui.add_space(8.0);
                if offered && ghost_button(ui, "Try again").clicked() {
                    self.start_fast_start(ctx);
                }
            }
        }
    }

    /// The receive address on the waiting screen. A new wallet has no history
    /// to wait for: its address can be given out while the chain catches up.
    fn startup_address_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !matches!(self.vault_ui.custody, Custody::Unlocked | Custody::Legacy) {
            self.startup_address = None;
            return;
        }
        if self.startup_address.is_none() {
            // try_lock: the scanner may hold the wallet, and this screen must
            // never wait for it.
            self.startup_address = self
                .wallet
                .try_lock()
                .ok()
                .and_then(|wallet| wallet.address())
                .map(|address| address.encode());
        }
        let Some(address) = self.startup_address.clone() else {
            return;
        };
        ui.add_space(16.0);
        divider(ui);
        field_label(ui, "Your address", None);
        if copyable(ui, &address, true) {
            self.toasts.success(ctx, "Address copied");
        }
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "You can give it out already. Payments sent to it show up here once the wallet \
                 has caught up.",
            )
            .size(12.0)
            .color(TEXT_FAINT),
        );
    }

    pub fn request_vault(&mut self, action: crate::vault_ui::Action, ctx: &egui::Context) {
        if action == crate::vault_ui::Action::Lock || action == crate::vault_ui::Action::Prepare {
            self.clear_wallet_views();
            ctx.data_mut(|data| data.remove::<String>(egui::Id::new("counter-confirm-remove")));
        }
        self.vault_ui.start(
            action,
            self.wallet.clone(),
            self.wallet_paused.clone(),
            self.data_lock.clone(),
            self.network,
            ctx.clone(),
        );
    }

    fn clear_wallet_views(&mut self) {
        self.rewards.conceal();
        self.activity_primed = false;
        self.coin_flash_at = None;
        self.retry_payment = None;
        self.startup_complete = false;
        self.startup_ready_since = None;
        self.startup_connection_view = false;
        self.startup_address = None;
        self.last_sync_at = None;
        self.reveal_seed = false;
        self.reveal_mnemonic = false;
        self.reveal_view_key = false;
        self.recovery_studio.clear();
        // A Proof Card names an address, an amount and a memo. None of them is
        // a key, and all of them are this wallet's business rather than the
        // next person's at the same screen.
        self.proof_input.zeroize();
        self.proof_result = None;
        self.till_reference.zeroize();
        self.till_amount.zeroize();
        self.till_description.zeroize();
        // An Air package names an address and an amount, and the frames on
        // screen are a transaction. None of it is a key; all of it is this
        // wallet's business rather than the next person's at the same screen.
        self.air_input.zeroize();
        self.air_incoming = None;
        self.air_frames.clear();
        self.air_frame_at = 0;
        self.air_note = None;
        self.air_error = None;
        self.send_to.zeroize();
        self.send_amount.zeroize();
        self.send_memo.zeroize();
        self.send_confirm = false;
        self.book_name.zeroize();
        self.book_addr.zeroize();
        self.activity_filter.zeroize();
        self.toasts.clear();
        if let Ok(mut signal) = self.sync_signal.try_lock() {
            *signal = None;
        }
    }

    pub fn show_vault_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.vault_ui.refresh(&self.wallet);
        let available = cfg!(any(unix, windows)) && self.data_lock.is_some();
        if let Some(action) = self.vault_ui.show(ui, available) {
            self.request_vault(action, ctx);
        }
        if matches!(self.vault_ui.custody, Custody::Unlocked | Custody::Locked) {
            ui.add_space(14.0);
            if let Some(mode) = crate::views::auto_lock_card(ui, self.vault_ui.auto_lock) {
                self.set_auto_lock(mode);
            }
        }
    }

    fn vault_gate(&mut self, ctx: &egui::Context) -> bool {
        self.vault_ui.refresh(&self.wallet);
        let (focused, activity) = ctx.input(|input| (input.raw.focused, !input.events.is_empty()));
        if let Some(setup) = &mut self.onboarding {
            setup.observe_activity(focused, self.window_hidden, activity, Instant::now());
        }
        let auto_lock =
            self.vault_ui
                .observe_activity(focused, self.window_hidden, activity, Instant::now());
        if auto_lock || self.vault_ui.needs_lock() {
            self.request_vault(crate::vault_ui::Action::Lock, ctx);
        }
        if self.vault_ui.poll(&self.wallet, &self.wallet_paused) {
            if self.vault_ui.has_snapshot && self.onboarding.is_some() {
                self.onboarding = None;
                if self.vault_ui.custody == Custody::Locked && self.vault_ui.error.is_none() {
                    self.ack_backup();
                }
            }
            if self.vault_ui.custody == Custody::Unlocked && self.node.is_none() {
                self.start_node();
            }
        }
        if let Some(result) = self.vault_ui.payment_result.take() {
            self.send_busy = false;
            if matches!(self.vault_ui.custody, Custody::Unlocked | Custody::Legacy) {
                self.payment_feedback(result, ctx);
            } else {
                self.vault_ui.error = Some("A payment operation finished while the wallet was being secured. Unlock and check Activity before creating another payment.".into());
            }
        }
        let blocked = self.vault_ui.busy()
            || self.vault_ui.needs_lock()
            || matches!(self.vault_ui.custody, Custody::Locked | Custody::Failed)
            || (self.vault_ui.custody == Custody::Migration && self.onboarding.is_none())
            || (self.vault_ui.custody == Custody::Empty && self.onboarding.is_none());
        if blocked {
            if self.shots.is_some() {
                // Dev capture only: photograph the live chrome with empty
                // fixture data. Production never takes this branch.
                return false;
            }
            self.wallet_paused.store(true, Ordering::SeqCst);
            ctx.request_repaint_after(Duration::from_millis(100));
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::none()
                        .fill(Color32::TRANSPARENT)
                        .inner_margin(egui::Margin {
                            left: 28.0,
                            right: 28.0,
                            top: 28.0 + Self::title_clearance(),
                            bottom: 28.0,
                        }),
                )
                .show(ctx, |ui| {
                    let tip = self.tip_height();
                    let peers = self.status.as_ref().map(|s| s.live_peers).unwrap_or(0);
                    screen_header(
                        ui,
                        &self.network.to_string(),
                        &[
                            (
                                &if tip > 0 {
                                    format!("Chain height {}", format_int(tip))
                                } else {
                                    "Reading the chain".to_owned()
                                },
                                if tip > 0 { SUCCESS } else { TEXT_FAINT },
                            ),
                            (
                                &format!("{peers} peers"),
                                if peers > 0 { TEXT_DIM } else { TEXT_FAINT },
                            ),
                            (WALLET_VERSION, TEXT_FAINT),
                        ],
                    );
                    ui.add_space(GAP_XL);
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .show(ui, |ui| {
                            narrow_column(ui, 620.0, |ui| self.show_vault_settings(ui, ctx));
                        });
                });
        } else if self.view != View::Settings {
            self.vault_ui.clear_fields();
        }
        blocked
    }

    /// Rough time left on the chain load, phrased as a person would say it.
    ///
    /// Measured, not assumed: the first sighting of the load is remembered,
    /// and the rate since then is extrapolated. Returns `None` until there is
    /// enough of a sample to be worth showing — an estimate from two seconds
    /// of data swings between "1 minute" and "3 hours" and teaches people to
    /// ignore the number.
    pub fn load_eta(&mut self, done: u64, total: u64) -> Option<String> {
        if total == 0 || done >= total {
            return None;
        }
        let (started, from) = *self.load_started.get_or_insert((Instant::now(), done));
        let elapsed = started.elapsed().as_secs_f64();
        let progressed = done.saturating_sub(from);
        if elapsed < 20.0 || progressed < 200 {
            return None;
        }
        let per_sec = progressed as f64 / elapsed;
        if per_sec <= 0.0 {
            return None;
        }
        let secs = (total - done) as f64 / per_sec;
        Some(if secs < 90.0 {
            "a minute".to_string()
        } else if secs < 5400.0 {
            format!("{} minutes", (secs / 60.0).round() as u64)
        } else {
            format!("{:.1} hours", secs / 3600.0)
        })
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() {
            self.tray = Tray::new();
        }
        if let Some(tray) = &self.tray {
            match tray.poll() {
                Some(TrayAction::Show) => {
                    // No flag to clear here: it is read from the window.
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                Some(TrayAction::Quit) => {
                    self.want_quit = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                None => {}
            }
        }
        if self.want_quit {
            return;
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.close_to_tray {
            // Minimised, not hidden — and that is a measured distinction, not
            // a preference.
            //
            // `Visible(false)` took the last window off the screen, and with
            // it the event loop: a probe logging a heartbeat every forty
            // frames printed nothing more after the window went away, and the
            // process was gone seconds later. So "close to tray" did not keep
            // the wallet running in the background at all — it ended it. And
            // the way back was supposed to be the menu-bar item, whose polling
            // lives in `update`, in the very loop that had just stopped. A
            // window nobody could restore and a menu that could never answer.
            //
            // A minimised window keeps the loop, the process and the mining
            // alive — verified the same way — and the operating system itself
            // brings it back from the Dock or the taskbar, with no polling of
            // ours in the path.
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }
    }
}

fn proxy_file(datadir: &std::path::Path) -> PathBuf {
    datadir.join("socks_proxy")
}

fn load_proxy(datadir: &std::path::Path) -> String {
    if let Ok(s) = std::env::var("NIGHTFALL_PROXY") {
        if !s.trim().is_empty() {
            return s;
        }
    }
    std::fs::read_to_string(proxy_file(datadir))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| nightfall_p2p::DEFAULT_TOR_PROXY.to_string())
}

fn save_flag(datadir: &std::path::Path, name: &str, on: bool) {
    let path = datadir.join(name);
    let _ = if on {
        std::fs::write(path, "1")
    } else {
        std::fs::write(path, "0")
    };
}

fn load_flag(datadir: &std::path::Path, name: &str, default: bool) -> bool {
    std::fs::read_to_string(datadir.join(name))
        .ok()
        .map(|s| matches!(s.trim(), "1" | "true" | "yes"))
        .unwrap_or(default)
}

fn load_auto_lock(datadir: &std::path::Path) -> crate::vault_ui::AutoLock {
    std::fs::read_to_string(datadir.join("auto_lock"))
        .map(|text| crate::vault_ui::AutoLock::parse(&text))
        .unwrap_or_default()
}

fn load_backup_acked(datadir: &std::path::Path) -> bool {
    load_flag(datadir, "backup_acked", false)
}

fn load_close_to_tray(datadir: &std::path::Path) -> bool {
    // Off by default, so the red button and the yellow one mean different
    // things: red closes the wallet, yellow puts it in the Dock and mining
    // carries on. With this on they both minimised, which is one button too
    // many for one behaviour.
    load_flag(datadir, "close_to_tray", false)
}

fn load_mining_threads(datadir: &std::path::Path) -> usize {
    if let Ok(s) = std::env::var("NF_MINING_THREADS") {
        if let Ok(n) = s.parse::<usize>() {
            if n > 0 {
                return n.clamp(1, 64);
            }
        }
    }
    std::fs::read_to_string(datadir.join("mining_threads"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|n: &usize| *n > 0)
        .unwrap_or_else(nightfall_crypto::default_threads)
        .clamp(1, 64)
}

fn save_mining_threads(datadir: &std::path::Path, n: usize) {
    let _ = std::fs::write(datadir.join("mining_threads"), n.to_string());
}

fn fetch_public_tip() -> Result<(String, u64, String), String> {
    // A direct HTTPS request would show this machine's address to the site,
    // which is exactly what the lockdown promises not to do.
    if nightfall_p2p::privacy_lockdown_enabled() {
        return Err(
            "privacy lockdown is on: Core does not contact nightfallcoin.org directly".into(),
        );
    }
    let body: serde_json::Value = ureq::get("https://nightfallcoin.org/network.json")
        .timeout(Duration::from_secs(8))
        .call()
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| e.to_string())?;
    let tip = body
        .get("tip")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let height = body.get("tip_height").and_then(|v| v.as_u64()).unwrap_or(0);
    let genesis = body
        .get("genesis")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if tip.is_empty() && genesis.is_empty() {
        return Err("nightfallcoin.org returned no tip".into());
    }
    Ok((tip, height, genesis))
}

fn arg_or(flag: &str, default: String) -> String {
    args_all(flag).into_iter().next().unwrap_or(default)
}

fn args_all(flag: &str) -> Vec<String> {
    let args: Vec<String> = std::env::args().collect();
    let eq = format!("{flag}=");
    let mut out = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if a == flag {
            if let Some(v) = args.get(i + 1) {
                if !v.starts_with('-') {
                    out.push(v.clone());
                }
            }
        } else if let Some(v) = a.strip_prefix(&eq) {
            out.push(v.to_string());
        }
    }
    out
}

fn save_proxy(datadir: &std::path::Path, value: &str) {
    let path = proxy_file(datadir);
    if value.is_empty() {
        let _ = std::fs::remove_file(path);
    } else {
        let _ = std::fs::write(path, value);
    }
}

/// Parse a decimal NIGHT amount into darks.
///
/// The rules and the wording live in `nightfall_wallet::amount_input`, which
/// Core, the browser wallet and the mobile wallet all call. They used to have
/// one of these each, and the copies had drifted: `.5` was half a NIGHT in two
/// of them and an error in this one, and `+5` was five NIGHT in two of them and
/// an error here. Two wallets from one project disagreeing about what a typed
/// amount means is a defect regardless of which reading is the better one.
pub fn parse_amount(s: &str) -> Result<u64, String> {
    nightfall_wallet::amount_input::parse_night(s).map_err(|e| e.to_string())
}

impl Drop for App {
    fn drop(&mut self) {
        // The desktop window may close while the node still owns the datadir.
        // Persist and close workers before releasing the shared directory lock.
        if let Some(node) = self.node.take() {
            if let Err(error) = node.shutdown() {
                tracing::error!("Core node shutdown failed: {error:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_amount, App};
    use nightfall_types::DARKS_PER_NIGHT;

    #[test]
    fn parses_whole_and_fractional_amounts() {
        assert_eq!(parse_amount("1").unwrap(), DARKS_PER_NIGHT);
        assert_eq!(parse_amount("0.5").unwrap(), DARKS_PER_NIGHT / 2);
        assert_eq!(
            parse_amount("2.25").unwrap(),
            2 * DARKS_PER_NIGHT + 25_000_000
        );
        assert_eq!(parse_amount("0.00000001").unwrap(), 1);
        assert_eq!(parse_amount("1,5").unwrap(), DARKS_PER_NIGHT + 50_000_000);
    }

    #[test]
    fn rejects_bad_amounts() {
        assert!(parse_amount("").is_err());
        assert!(parse_amount("0").is_err());
        assert!(parse_amount("-1").is_err());
        assert!(parse_amount("abc").is_err());
        assert!(parse_amount("0.123456789").is_err());
    }

    /// The page never runs under the rail that floats over it.
    ///
    /// This used to pin the old formula's output — a fraction of the window
    /// width — which stopped meaning anything once the rail became a sheet
    /// standing outside the plate. The number to hold is not 286.7; it is that
    /// the content starts clear of wherever the rail actually reaches, at
    /// every width, with a gap wide enough to read as a gap.
    #[test]
    fn the_page_starts_clear_of_the_floating_rail() {
        for width in [940.0_f32, 1024.0, 1100.0, 1280.0, 1600.0, 1920.0, 2560.0] {
            let rail_right = crate::widgets::WINDOW_INSET
                + crate::widgets::RAIL_LEFT
                + App::rail_width_for(width);
            let plate_left = crate::widgets::WINDOW_INSET + crate::widgets::PLATE_LEFT;
            let overhang = rail_right - plate_left;
            let reserve = App::nav_reserve_for(width);
            assert!(
                reserve >= overhang + 20.0,
                "at {width}px the page starts {reserve} into the plate while the \
                 rail reaches {overhang} — the first card would sit under it",
            );
        }
        // The rail itself gets out of the way on a narrow window.
        assert_eq!(App::rail_width_for(1024.0), 208.0);
        assert_eq!(App::rail_width_for(1280.0), 224.0);
        assert!(App::nav_reserve_for(1024.0) < App::nav_reserve_for(1280.0));
    }

    /// The two spellings that used to depend on which wallet you were holding.
    /// Core now reads `.5` as half a NIGHT, where it used to refuse it, and the
    /// browser and mobile wallets now refuse `+5`, where they used to read it
    /// as five. Pinned here as well as in `amount_input` because this is where
    /// someone looking for Core's behaviour will look.
    #[test]
    fn agrees_with_the_other_wallets_about_the_two_awkward_spellings() {
        assert_eq!(parse_amount(".5").unwrap(), DARKS_PER_NIGHT / 2);
        assert!(parse_amount("+5").is_err());
    }

    #[test]
    fn scan_failure_blocks_spending_until_success_without_popups() {
        use super::*;
        let root =
            std::env::temp_dir().join(format!("nightfall-scan-warning-{}", std::process::id()));
        let mut app = App::new(NetworkId::Devnet, root);
        let ctx = egui::Context::default();
        app.send_confirm = true;
        *app.sync_signal.lock().unwrap() =
            Some(Err("public test: canonical anchor changed".into()));
        app.drain_sync_signal(&ctx);
        assert!(!app.send_confirm);
        assert!(app.wallet_sync_error.is_some());
        assert!(app.toasts.is_empty());
        app.drain_sync_signal(&ctx);
        app.poll_status();
        assert!(app.wallet_sync_error.is_some());
        assert!(app.last_sync_at.is_none());
        *app.sync_signal.lock().unwrap() = Some(Ok(0));
        app.drain_sync_signal(&ctx);
        assert!(app.wallet_sync_error.is_none());
        assert!(app.toasts.is_empty());
        assert!(app.last_sync_at.is_some());
        assert!(app.node.is_none());
    }

    #[test]
    fn startup_stays_visible_across_scan_gaps_and_never_flashes_back_after_ready() {
        use super::*;
        let root =
            std::env::temp_dir().join(format!("nightfall-startup-latch-{}", std::process::id()));
        let mut app = App::new(NetworkId::Devnet, root);
        let start = Instant::now();
        assert!(app.settle_startup(false, start));
        assert!(app.settle_startup(true, start + Duration::from_secs(1)));
        assert!(app.settle_startup(false, start + Duration::from_secs(2)));
        assert!(app.settle_startup(true, start + Duration::from_secs(3)));
        assert!(app.settle_startup(true, start + Duration::from_millis(4900)));
        assert!(!app.settle_startup(true, start + Duration::from_secs(5)));
        assert!(!app.settle_startup(false, start + Duration::from_secs(6)));
        app.clear_wallet_views();
        assert!(app.settle_startup(false, start + Duration::from_secs(7)));
        assert!(app.last_sync_at.is_none());
    }

    #[test]
    fn reward_sound_defaults_on_and_persists_both_toggle_directions() {
        use super::*;
        let root =
            std::env::temp_dir().join(format!("nightfall-reward-pref-{}", std::process::id()));
        assert!(!root.exists());
        let mut app = App::new(NetworkId::Devnet, root.clone());
        assert!(app.reward_sound);
        app.set_reward_sound(false);
        assert!(!app.reward_sound && app.reward_sound_error.is_none());
        drop(app);
        let mut reopened = App::new(NetworkId::Devnet, root.clone());
        assert!(!reopened.reward_sound);
        reopened.set_reward_sound(true);
        assert!(load_flag(&root, "reward_sound", false));
        std::fs::remove_file(root.join("reward_sound")).unwrap();
        std::fs::create_dir(root.join("reward_sound")).unwrap();
        reopened.set_reward_sound(false);
        assert!(reopened.reward_sound && reopened.reward_sound_error.is_some());
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scan_progress_renders_without_waiting_for_wallet_and_conceals_secrets() {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "nightfall-scan-ui-{}-{}",
            std::process::id(),
            nightfall_storage::now_unix()
        ));
        let mut app = App::new(NetworkId::Devnet, root);
        assert!(app.node.is_none());
        let wallet = app.wallet.clone();
        let access = app.wallet_scan_access.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let scanner = std::thread::spawn(move || {
            let _access = access.lock().unwrap();
            let _wallet = wallet.lock().unwrap();
            ready_tx.send(()).unwrap();
            // Bounds a regression that accidentally takes either lock in UI.
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(app.wallet_scan_access.try_lock().is_err());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let started = Instant::now();
        for width in [320.0, 620.0, 1180.0] {
            app.reveal_seed = true;
            app.reveal_mnemonic = true;
            app.reveal_view_key = true;
            let mut used = egui::Rect::NOTHING;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 780.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    used = app.scan_wait_panel(ctx);
                },
            );
            assert!(!app.reveal_seed && !app.reveal_mnemonic && !app.reveal_view_key);
            assert!(
                used.right() <= width + 1.0,
                "scan panel overflow: width={width}, rect={used:?}"
            );
        }
        let elapsed = started.elapsed();
        let _ = release_tx.send(());
        scanner.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(5),
            "UI waited for the scan: {elapsed:?}"
        );
        assert!(app.wallet_scan_access.try_lock().is_ok());
    }

    #[test]
    #[cfg(unix)]
    fn onboarding_publication_discards_setup_and_never_starts_a_node() {
        use super::*;
        // The clock alone is not a unique name: these run in parallel
        // threads of one process, and the platform does not hand each of
        // them a distinct nanosecond. Two fixtures then race for the same
        // directory and one loses. The counter makes the name unique by
        // construction; the clock stays so leftovers remain readable.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "nightfall-onboarding-shell-{}-{nonce}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let lock = Arc::new(nightfall_storage::dirlock::acquire(&root).unwrap());
        let mut app = App::with_data_lock(NetworkId::Devnet, lock.clone());
        assert!(app.onboarding.is_some() && app.node.is_none());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        app.vault_ui.start_provision(
            app.wallet.clone(),
            app.wallet_paused.clone(),
            Some(lock.clone()),
            NetworkId::Devnet,
            crate::onboarding::ProvisionRequest {
                source: crate::onboarding::ProvisionSource::Words(zeroize::Zeroizing::new(
                    nightfall_crypto::WalletKeys::from_seed([0; 32]).to_mnemonic(),
                )),
                password: zeroize::Zeroizing::new("public unfunded shell test password".into()),
            },
            ctx.clone(),
        );
        let deadline = Instant::now() + Duration::from_secs(180);
        while app.vault_ui.busy() {
            let _ = ctx.run(
                egui::RawInput {
                    focused: false,
                    ..Default::default()
                },
                |ctx| {
                    assert!(app.vault_gate(ctx));
                },
            );
            assert!(app.node.is_none());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.vault_ui.error.is_none());
        assert!(app.onboarding.is_none() && app.backup_acked);
        assert_eq!(app.vault_ui.custody, Custody::Locked);
        assert!(app.wallet_paused.load(Ordering::SeqCst));
        drop(app);
        let app = App::with_data_lock(NetworkId::Devnet, lock.clone());
        assert!(app.node.is_none() && app.onboarding.is_none());
        assert!(app.backup_acked && app.wallet_paused.load(Ordering::SeqCst));
        drop(app);
        drop(lock);
        assert!(root
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("nightfall-onboarding-shell-"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wallet_startup_errors_do_not_start_a_node_or_offer_a_replacement() {
        use super::App;
        use nightfall_types::NetworkId;
        use std::fs;
        for case in ["vault", "broken-db", "orphan-db", "interrupted-save"] {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "nightfall-startup-test-{}-{nonce}-{case}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();
            match case {
                "vault" => {
                    fs::create_dir(root.join("core.seed.vault")).unwrap();
                }
                "broken-db" => {
                    fs::write(root.join("core.seed"), "00".repeat(32)).unwrap();
                    fs::write(root.join("core.seed.outputs.json"), b"broken JSON").unwrap();
                }
                "orphan-db" => {
                    fs::write(
                        root.join("core.seed.outputs.json"),
                        br#"{"outputs":[],"scanned_to":75}"#,
                    )
                    .unwrap();
                }
                "interrupted-save" => {
                    fs::write(
                        root.join("core.seed.outputs.json.tmp"),
                        b"unfinished database",
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
            let app = App::new(NetworkId::Devnet, root.clone());
            assert!(app.wallet_load_error.is_some(), "{case}");
            assert!(app.onboarding.is_none(), "{case}");
            assert!(app.node.is_none(), "{case}");
            assert!(app.wallet.lock().unwrap().address().is_none(), "{case}");
            assert!(!root.join("blocks.bin").exists());
            if case != "broken-db" {
                assert!(!root.join("core.seed").exists());
            } else {
                assert_eq!(
                    fs::read(root.join("core.seed.outputs.json")).unwrap(),
                    b"broken JSON"
                );
            }
            drop(app);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn wallet_startup_error_card_fits_supported_widths() {
        use eframe::egui;
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        for width in [320.0, 620.0, 884.0] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 900.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let right = ui.max_rect().right();
                    super::wallet_load_error_panel(ui, "Encrypted wallet or interrupted vault migration found. Plaintext fallback and replacement seeds are disabled.");
                    assert!(ui.min_rect().right() <= right + 1.0, "overflow at {width}");
                });
            });
        }
    }
}
