//! The eight Core views, sharing the web wallet's visual hierarchy.

use crate::app::{parse_amount, App, View, DEFAULT_FEE_DARKS};
use crate::theme::*;
use crate::widgets::*;
use eframe::egui::{self, Color32, RichText, Rounding, Stroke, Vec2};
use nightfall_crypto::Address;
use nightfall_node::SyncHold;
use nightfall_storage::now_unix;
use nightfall_types::{
    Amount, NetworkId, DARKS_PER_NIGHT, MAX_SUPPLY_NIGHT, TARGET_BLOCK_TIME_SECS,
};
// Not to be confused with `vault_ui::PaymentRequest`, which is a job handed to
// the payment worker — a payment this wallet is about to make. This one is what
// somebody else asked for, before anyone has agreed to it.
use nightfall_wallet::payment_request::PaymentRequest;
use nightfall_wallet::Direction;
use std::time::{Duration, Instant};

/// One line saying what a page is for. Rendered as the topbar's subtitle.
pub fn page_description(view: View) -> &'static str {
    match view {
        View::Dashboard => "Your balance, recent activity and network health at a glance.",
        View::Send => "Choose a recipient, enter an amount and review the total before sending.",
        View::Receive => "Your address, and the invoices you are waiting to be paid.",
        View::Activity => "Payments, mining rewards, confirmation status and receipts.",
        View::Mining => "Manage CPU usage and follow your mining performance.",
        View::Network => "Check connectivity, synchronization and network privacy.",
        View::Settings => "Manage backups, privacy and wallet maintenance.",
    }
}

/// Kept for the layout test, which measures the description at each width.
pub fn page_intro(view: View, ui: &mut egui::Ui) {
    let _ = (page_description(view), ui);
}

/// Keep related tools on their parent page without burying them beneath a
/// long form or transaction history. Only this non-sensitive selection lives
/// in egui memory; wallet state and payment drafts stay in App.
fn workspace_switch(ui: &mut egui::Ui, key: &'static str, labels: &[&str]) -> usize {
    let id = egui::Id::new(("page-workspace", key));
    let mut selected = ui
        .ctx()
        .data(|data| data.get_temp::<usize>(id))
        .unwrap_or(0);
    selected = selected.min(labels.len().saturating_sub(1));
    if let Some(next) = segmented(ui, key, labels, selected) {
        selected = next;
    }
    ui.ctx().data_mut(|data| data.insert_temp(id, selected));
    ui.add_space(GAP_MD);
    selected
}

fn select_workspace(ctx: &egui::Context, key: &'static str, selected: usize) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::new(("page-workspace", key)), selected));
}

/// The node is on a branch it can never leave by itself, and why — with the
/// one thing that fixes it.
///
/// `gap` is how far back the branch left the network's chain, when the node
/// knows. 0.9.5 showed this on the dashboard; 1.0.5's startup screen hid the
/// dashboard until the chain matched, which on a dead branch is never, and
/// said only "Checking the current chain". Shared by both places so the two
/// cannot drift apart again.
/// Blocks mined here that no other node has, before the dashboard says so.
/// At the 15-second target this is about five minutes.
const SOLO_WARN_BLOCKS: u64 = 20;

/// This node mines, and nobody else has its blocks. Not proof of a fork, but
/// how every fork starts, and the user can do something about it.
pub(crate) fn solo_run_notice(ui: &mut egui::Ui, unconfirmed: u64) {
    status_banner(
        ui,
        WARN,
        "Your last blocks have not reached the network",
        &format!(
            "No other node has shown it has the last {} blocks mined here. If the network \
             continued without them, their rewards are lost. Check your internet connection and \
             the peers under Network. Mining pauses by itself at {} blocks, so that this node \
             can still rejoin.",
            format_int(unconfirmed),
            nightfall_node::runtime::SOLO_RUN_LIMIT
        ),
        true,
        |_| {},
    );
}

pub(crate) fn dead_branch_notice(app: &mut App, ui: &mut egui::Ui, gap: Option<u64>) {
    let body = match gap {
        // A pruned node can be unable to rewind a shorter fork too; the limit
        // is not the reason then.
        Some(gap) if gap > nightfall_consensus::MAX_REORG_DEPTH as u64 => format!(
            "This copy of the chain left the network's chain {} blocks back — past the \
             {}-block limit a node may rewind by itself, so it will not catch up on its own. \
             Resync the chain file. Your seed, wallet and pending payments stay. Coins mined \
             on this branch do not exist on the network's chain and are gone.",
            format_int(gap),
            nightfall_consensus::MAX_REORG_DEPTH
        ),
        _ => "The node keeps receiving a chain it cannot switch to, so it will not catch up \
                 on its own. Resync the chain file. Your seed, wallet and pending payments stay. \
                 Coins mined only on this copy of the chain are gone."
            .to_string(),
    };
    status_banner(ui, DANGER, "Stuck on a dead branch", &body, true, |ui| {
        ui.add_space(10.0);
        if app.resync_confirm {
            ui.label(
                RichText::new(
                    "The current chain file is moved into a backup folder and the chain is \
                     downloaded again. This can take minutes to hours.",
                )
                .size(11.5)
                .color(WARN),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if primary_button(ui, "  Resync now  ", true).clicked() {
                    app.resync_chain(ui.ctx());
                }
                if ghost_button(ui, "Cancel").clicked() {
                    app.resync_confirm = false;
                }
            });
        } else if ghost_button(ui, "Resync chain, keep wallet").clicked() {
            app.resync_confirm = true;
        }
    });
}

pub(crate) fn open_settings_section(app: &mut App, ctx: &egui::Context, section: usize) {
    select_workspace(ctx, "settings", section);
    app.view = View::Settings;
}

#[cfg(test)]
pub fn select_workspace_for_test(ctx: &egui::Context, key: &'static str, selected: usize) {
    select_workspace(ctx, key, selected);
}

fn night(darks: u64) -> String {
    let whole = darks / DARKS_PER_NIGHT;
    let frac = darks % DARKS_PER_NIGHT;
    format!("{}.{:08}", format_int(whole), frac)
}

/// An amount as the amount field accepts it: no thousands separators.
///
/// MAX used to write `night()` into the field and strip a narrow no-break
/// space that `format_int` no longer produces — it writes commas now — so
/// from 1,000 NIGHT up MAX filled in "2,747.99900000" and the field's own
/// parser refused it.
fn amount_field_text(darks: u64) -> String {
    night(darks).replace([',', '\u{202F}'], "")
}

// `manual_is_multiple_of` does not exist on every toolchain we build with;
// `unknown_lints` keeps the older one from failing on the allow itself.
#[allow(unknown_lints)]
#[allow(clippy::manual_is_multiple_of)]
fn night_compact(darks: u64) -> String {
    if darks % DARKS_PER_NIGHT == 0 {
        return format_int(darks / DARKS_PER_NIGHT);
    }
    let whole = darks / DARKS_PER_NIGHT;
    let frac = format!("{:08}", darks % DARKS_PER_NIGHT);
    format!("{}.{}", format_int(whole), frac.trim_end_matches('0'))
}

// ------------------------------------------------------------- dashboard ---

pub fn dashboard(app: &mut App, ui: &mut egui::Ui) {
    let tip = app.tip_height();
    let maturity = app.maturity();
    let balances = app
        .wallet
        .lock()
        .map(|w| w.balances(tip, maturity))
        .unwrap_or_default();

    let (blocks, peers, mempool, difficulty, supply_ok, minted, burned) = app
        .status
        .as_ref()
        .map(|s| {
            (
                s.blocks,
                s.live_peers,
                s.mempool,
                s.difficulty,
                s.supply_ok,
                s.minted,
                s.burned_fees,
            )
        })
        .unwrap_or((0, 0, 0, 0, false, 0, 0));

    let loading = app.status.as_ref().map(|s| s.loading).unwrap_or(false);
    let sync_hold = app
        .status
        .as_ref()
        .map(|s| s.sync_hold)
        .unwrap_or(SyncHold::Synced);

    if loading {
        let outer = ui.available_width();
        egui::Frame::none()
            .fill(glass_alert(ACCENT))
            .stroke(Stroke::NONE)
            .rounding(Rounding::same(ROUND))
            .inner_margin(egui::Margin::same(16.0))
            .show(ui, |ui| {
                fill_width(ui, (outer - 32.0).max(0.0));
                ui.horizontal(|ui| {
                    dot(ui, ACCENT, true);
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Loading the chain from disk")
                            .size(14.0)
                            .color(ACCENT)
                            .strong(),
                    );
                });
                ui.add_space(10.0);

                // A count with no denominator is not progress, it is a number
                // that keeps changing. This load takes many minutes on a full
                // chain, and for that whole time the old panel said only how
                // far it had got — no total, no fraction, no idea whether that
                // meant nearly done or barely started. People reasonably
                // concluded the wallet had hung.
                let total = app.status.as_ref().map(|s| s.loading_total).unwrap_or(0);

                if total > 0 {
                    let frac = (blocks as f32 / total as f32).clamp(0.0, 1.0);
                    progress(
                        ui,
                        frac,
                        &format!(
                            "{} of {} blocks · {:.0}%",
                            format_int(blocks),
                            format_int(total),
                            frac * 100.0
                        ),
                    );
                    ui.add_space(8.0);
                    if let Some(left) = app.load_eta(blocks, total) {
                        ui.label(
                            RichText::new(format!("about {left} left"))
                                .size(12.0)
                                .color(TEXT_DIM),
                        );
                        ui.add_space(6.0);
                    }
                } else {
                    ui.label(
                        RichText::new(format!("{} blocks read", format_int(blocks)))
                            .size(12.5)
                            .color(TEXT_DIM),
                    );
                    ui.add_space(6.0);
                }

                ui.label(
                    RichText::new(
                        "Every proof of work in the file is being re-derived. This is not \
                         a network sync and nothing is being downloaded — peers stay \
                         closed so this node does not advertise genesis. Your coins are \
                         already on disk.",
                    )
                    .size(12.0)
                    .color(TEXT_DIM),
                );
            });
        ui.add_space(14.0);
    }

    // Chain catch-up and reorgs are background state, not user alerts. A dead
    // branch is neither: nothing resolves it except a resync, so it is said.
    if let SyncHold::DeadBranch { gap } = sync_hold {
        dead_branch_notice(app, ui, Some(gap));
        ui.add_space(14.0);
    } else {
        let unconfirmed = app
            .status
            .as_ref()
            .map(|s| s.unconfirmed_blocks)
            .unwrap_or(0);
        if app.is_mining() && app.network != NetworkId::Devnet && unconfirmed >= SOLO_WARN_BLOCKS {
            solo_run_notice(ui, unconfirmed);
            ui.add_space(14.0);
        }
    }

    if !app.backup_acked {
        status_banner(
            ui,
            WARN,
            "Write down the 24 words",
            "Settings → Recovery shows the same 24 words the phone and browser wallets use. Anyone who sees them can spend. Keep an offline copy in a safe place.",
            false,
            |ui| {
                ui.add_space(10.0);
                if ghost_button(ui, "Open Backup").clicked() {
                    open_settings_section(app, ui.ctx(), 1);
                    // Navigation alone must not expose the recovery phrase.
                    app.reveal_mnemonic = false;
                }
            },
        );
        ui.add_space(14.0);
    }

    // --- balance hero: the one gradient surface in the app ---
    //
    // One number. Unlocking and pending sit under it as quiet lines, not as
    // chips competing with the figure they qualify. The chips used to be the
    // same visual weight as the balance, so "12 NIGHT" and "3 outputs" read
    // as two facts of equal rank.
    // The hero is deep enough for white, so the two actions sit on it as a
    // white pill and a clear one — the pastel gradient this replaced could
    // not carry a white button, which is why they used to live underneath.
    let count = app.wallet.lock().map(|w| w.output_count()).unwrap_or(0);
    let mut go_to = None;
    crate::fx::hero_card(ui, 256.0, app.coin_flash_amount(ui.ctx()), |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("SPENDABLE")
                    .size(11.0)
                    .color(INK)
                    .strong()
                    .extra_letter_spacing(1.2),
            );
            ui.add_space(6.0);
            let net = app.network.as_str().to_uppercase();
            let galley = ui.painter().layout_no_wrap(
                net.clone(),
                egui::FontId::proportional(10.0),
                Color32::WHITE,
            );
            let (r, _) =
                ui.allocate_exact_size(galley.size() + Vec2::new(14.0, 6.0), egui::Sense::hover());
            // White letters on an ink pill read on every part of the sky.
            ui.painter()
                .rect_filled(r, Rounding::same(999.0), with_alpha(INK, 210));
            ui.painter()
                .galley(r.center() - galley.size() / 2.0, galley, Color32::WHITE);
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            crate::fx::odometer(
                ui,
                egui::Id::new("hero-balance"),
                balances.available,
                8,
                46.0,
                INK,
            )
            .on_hover_text(format!("{} NIGHT", night(balances.available)));
            ui.add_space(10.0);
            ui.label(RichText::new("NIGHT").size(16.0).color(INK).strong());
        });
        ui.add_space(8.0);
        let mut parts = Vec::new();
        if balances.immature > 0 {
            parts.push(format!("{} unlocking", night_compact(balances.immature)));
        }
        if balances.pending_out > 0 {
            parts.push(format!("{} pending", night_compact(balances.pending_out)));
        }
        parts.push(format!(
            "{count} output{}",
            if count == 1 { "" } else { "s" }
        ));
        ui.label(RichText::new(parts.join("  ·  ")).size(12.5).color(INK));
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if crate::fx::hero_button(ui, "send", "Send", true).clicked() {
                go_to = Some(View::Send);
            }
            if crate::fx::hero_button(ui, "receive", "Receive", false).clicked() {
                go_to = Some(View::Receive);
            }
        });
    });
    if let Some(view) = go_to {
        app.view = view;
    }

    ui.add_space(GAP_MD);
    ui.horizontal_wrapped(|ui| {
        // The wallet syncs itself every few seconds; this is a status readout,
        // not a button. Nothing here should ever need clicking to stay current.
        //
        // "In sync" with no peers is a lie, and an expensive one: it is exactly
        // what lets someone keep mining a chain nobody will ever accept. With
        // nobody to be in sync *with*, the only honest thing to report is that
        // there is nobody.
        ui.add_space(6.0);
        let connected = peers > 0;
        let scanned = app.wallet.lock().map(|w| w.scanned_to()).unwrap_or(0);

        let loading = app.status.as_ref().map(|s| s.loading).unwrap_or(false);
        let (colour, pulse, text) = if loading {
            (
                WARN,
                true,
                format!("Loading chain · local block {}", format_int(blocks)),
            )
        } else if connected && (sync_hold != SyncHold::Synced || scanned != tip) {
            // Ahead of `syncing` on purpose. A catch-up is a sequence of short
            // passes, so `syncing` flips true and false several times a second
            // and the readout alternated between "Scanning…" and "Catching up"
            // fast enough to read as flicker. While the wallet is behind, that
            // it is behind is the stable fact worth showing; a pass running is
            // how it stops being behind, not separate news.
            (
                TEXT_DIM,
                false,
                "Connected · updating automatically".to_string(),
            )
        } else if connected {
            (
                SUCCESS,
                false,
                format!("In sync · block {}", format_int(scanned)),
            )
        } else if crate::app::IS_DEV_BUILD && app.network == NetworkId::Devnet {
            (
                TEXT_DIM,
                false,
                format!("Local Devnet · block {}", format_int(scanned)),
            )
        } else {
            (
                WARN,
                false,
                format!("No peers · local block {}", format_int(scanned)),
            )
        };

        dot(ui, colour, pulse);
        ui.add_space(2.0);
        ui.label(RichText::new(text).size(11.5).color(TEXT_DIM));
    });

    if let Some(reason) = peers_zero_reason(app, peers, blocks) {
        ui.add_space(8.0);
        ui.label(RichText::new(reason).size(11.5).color(TEXT_DIM));
    }

    let scanned = app.wallet.lock().map(|w| w.scanned_to()).unwrap_or(0);
    if !loading && tip > scanned {
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!(
                "Wallet scan {} / {} — coins in the last {} block{} are still being looked for.",
                format_int(scanned),
                format_int(tip),
                format_int(tip.saturating_sub(scanned)),
                if tip.saturating_sub(scanned) == 1 {
                    ""
                } else {
                    "s"
                }
            ))
            .size(11.5)
            .color(ACCENT_HI),
        );
    }

    if app.is_mining() && app.hashrate.current > 0.0 && difficulty > 0 {
        let secs = difficulty as f64 / app.hashrate.current.max(1.0);
        let eta = if secs < 90_000.0 {
            format!(
                "Your hashrate × this difficulty ≈ one block every {}",
                human_duration(secs)
            )
        } else {
            "A block at this hashrate is more than a day away.".to_string()
        };
        ui.add_space(6.0);
        ui.label(RichText::new(eta).size(11.5).color(ACCENT_HI));
    }

    // Mining is on and nothing is happening. Before 0.8.4 this was silent:
    // the switch said mining, the rate said 0, and the reason was in a log
    // line at the moment it scrolled past. One person on Discord ran for
    // hours like this without knowing.
    let idle = app.status.as_ref().map(|s| s.mining_idle).unwrap_or("");
    if app.is_mining() && !idle.is_empty() {
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!("Not mining right now — {idle}"))
                .size(11.5)
                .color(WARN),
        );
    }

    if balances.immature > 0 {
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!(
                "Mining rewards unlock after {maturity} blocks. They are yours already — just not spendable yet."
            ))
            .size(11.5)
            .color(TEXT_DIM),
        );
    }

    ui.add_space(GAP_LG);

    let now = now_unix();
    let tip_time = app.status.as_ref().map(|s| s.tip_time).unwrap_or(0);
    let last_age = now.saturating_sub(tip_time);
    let last_block = if loading || tip_time == 0 {
        "—".to_string()
    } else {
        ago(tip_time, now)
    };
    let last_color = if loading || tip_time == 0 {
        TEXT_DIM
    } else if last_age > 60 {
        WARN
    } else {
        TEXT
    };

    let net_hs = if loading || difficulty == 0 {
        0.0
    } else {
        difficulty as f64 / TARGET_BLOCK_TIME_SECS as f64
    };
    let net_label = if net_hs <= 0.0 {
        "—".to_string()
    } else {
        format_hashrate(net_hs)
    };

    let local_hs = app.hashrate.current;
    let (share_label, share_color) = if app.is_mining() && local_hs > 0.0 && net_hs > 0.0 {
        (format!("{:.2}%", 100.0 * local_hs / net_hs), ACCENT_HI)
    } else {
        ("—".to_string(), TEXT_DIM)
    };

    let next = next_unlock(app);
    let (unlock_label, unlock_color) = match next {
        Some((value, left)) => {
            let secs = left as f64 * TARGET_BLOCK_TIME_SECS as f64;
            (
                format!("{} · {}", night_compact(value), human_duration(secs)),
                WARN,
            )
        }
        None => ("—".to_string(), TEXT_DIM),
    };

    // Hero stays full width. These two cards sit *under* it, equal width,
    // same left and right edges. Putting them beside the hero is what left
    // the spendable number in a left column with a dead strip on the right.
    paired_cards(
        ui,
        "dashboard-node-hashrate",
        320.0,
        |ui| {
            titled_card(ui, "This node", |ui| {
                metric_grid(
                    ui,
                    &[
                        ("BLOCKS", format_int(blocks), TEXT),
                        (
                            "PEERS",
                            peers.to_string(),
                            if peers > 0 { SUCCESS } else { WARN },
                        ),
                        ("MEMPOOL", mempool.to_string(), TEXT),
                        ("DIFFICULTY", format_int(difficulty), TEXT),
                    ],
                    false,
                );
            });
        },
        |ui| {
            titled_card(ui, "Hashrate", |ui| {
                metric_grid(
                    ui,
                    &[
                        ("LAST BLOCK", last_block, last_color),
                        ("NETWORK HASH", net_label, TEXT),
                        ("YOUR SHARE", share_label, share_color),
                        ("NEXT UNLOCK", unlock_label, unlock_color),
                    ],
                    false,
                );
                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "Network hash is difficulty ÷ 15 s — an estimate, not a miner count. \
                         Your share is this machine against that estimate.",
                    )
                    .size(11.0)
                    .color(TEXT_DIM),
                );
            });
        },
    );

    ui.add_space(GAP_LG);

    paired_cards(
        ui,
        "dashboard-row2",
        320.0,
        |ui| {
            titled_card(ui, "Recent activity", |ui| {
                let entries: Vec<_> = app
                    .wallet
                    .lock()
                    .map(|w| w.history().iter().take(6).cloned().collect())
                    .unwrap_or_default();

                if entries.is_empty() {
                    empty_state(
                        ui,
                        "Nothing yet",
                        "Share your address or start mining. Incoming payments appear here.",
                    );
                    ui.horizontal(|ui| {
                        if ghost_button(ui, "Receive").clicked() {
                            app.view = View::Receive;
                        }
                    });
                } else {
                    let now = now_unix();
                    for e in &entries {
                        activity_row(ui, e, now);
                    }
                    ui.add_space(4.0);
                    if ghost_button(ui, "View all activity").clicked() {
                        app.view = View::Activity;
                    }
                }
            });
        },
        |ui| {
            titled_card(ui, "Network supply", |ui| {
                if loading {
                    ui.label(RichText::new("—").size(20.0).monospace().strong());
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Hidden until the chain file is in memory. Not zero.")
                            .size(11.5)
                            .color(TEXT_DIM),
                    );
                    return;
                }
                let circulating = minted.saturating_sub(burned);
                let pct = circulating as f64 / (MAX_SUPPLY_NIGHT as f64 * DARKS_PER_NIGHT as f64);

                ui.label(
                    RichText::new(format!("{} NIGHT", night(circulating)))
                        .size(20.0)
                        .monospace()
                        .strong(),
                );
                ui.add_space(3.0);
                ui.label(
                    RichText::new(format!(
                        "of {} max · {:.4}% issued",
                        format_int(MAX_SUPPLY_NIGHT),
                        pct * 100.0
                    ))
                    .size(11.5)
                    .color(TEXT_DIM),
                );
                ui.add_space(10.0);
                progress(ui, pct as f32, "");

                ui.add_space(14.0);
                kv(
                    ui,
                    "Mined",
                    RichText::new(night(minted)).monospace().color(TEXT),
                );
                kv(
                    ui,
                    "Burned in fees",
                    RichText::new(night(burned)).monospace().color(WARN),
                );

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    dot(ui, status_color(supply_ok), false);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(if loading {
                            "Supply proof waits until the file is loaded"
                        } else if supply_ok {
                            "Supply proof verified"
                        } else {
                            "Supply proof FAILED"
                        })
                        .size(12.0)
                        .color(status_color(supply_ok)),
                    );
                });
                ui.label(
                    RichText::new(
                        "Every node re-checks that no coin exists which was never mined.",
                    )
                    .size(10.5)
                    .color(TEXT_DIM),
                );
            });
        },
    );
}

/// One row of the Activity list.
///
/// The columns are allocated at fixed widths on purpose. The first version
/// asked `ui.available_width()` inside the row and subtracted a constant. That
/// number changes the moment the scroll bar appears, so every row measured a
/// slightly different width and the amounts walked sideways as you scrolled —
/// which is exactly what it looked like: a broken table. A right-aligned column
/// has to be pinned to a width the row cannot renegotiate.
/// One activity row, for the layout test. Same function, public name.
#[cfg(test)]
pub fn activity_row_for_test(ui: &mut egui::Ui, e: &nightfall_wallet::HistoryEntry, now: u64) {
    activity_row(ui, e, now)
}

fn activity_row(ui: &mut egui::Ui, e: &nightfall_wallet::HistoryEntry, now: u64) {
    // Only glyphs that exist in egui's bundled font — a missing one renders
    // as a tofu box, which is what made the first build look broken.
    // The tint says which way the money went before a single figure is read.
    // Sent was neutral white, which made an outgoing payment look like a note
    // rather than a movement; red is the convention every other wallet uses
    // and the one people already have in their heads.
    //
    // It is a wash, not an alarm — `tint` lays 13% of the colour over the
    // card. A failed or stuck payment is a different thing and still says so
    // in words.
    let (icon, color, sign) = match e.direction {
        Direction::Received => ("+", SUCCESS, "+"),
        Direction::Mined => ("*", ACCENT_HI, "+"),
        Direction::Sent => ("-", DANGER, "-"),
    };

    const ICON_W: f32 = 18.0;
    const H_MARGIN: f32 = 12.0;
    const GAP: f32 = 8.0;

    // The columns are shares of the room there is, not fixed numbers.
    //
    // The amount column used to be 150 points whatever the card was, and the
    // middle column had a floor of 90. In a narrow card — the Dashboard's
    // left-hand list on a 1400-point window is about 380 — those three fixed
    // parts add up to more than the row has, so the row overflows. And an
    // overflowing child *widens its parent*, so the next row sees more room
    // and takes it: the five rows measured 407, 432, 455, 475 and 495 inside
    // a 382-point card, fanning out to the right until the last one ran under
    // the card beside it.
    //
    // Now the three parts are computed to add up to exactly `inner`, so a row
    // can never be wider than the card, and a narrow card gets a narrow
    // amount column instead of a broken layout.
    let full = ui.available_width();
    let inner = (full - H_MARGIN * 2.0).max(80.0);
    let amount_w = (inner * 0.34).clamp(84.0, 150.0);
    let mid = (inner - ICON_W - amount_w - GAP * 2.0).max(40.0);

    egui::Frame::none()
        .fill(glass_alert(color))
        .stroke(Stroke::NONE)
        .rounding(Rounding::same(ROUND_SM))
        .inner_margin(egui::Margin::symmetric(H_MARGIN, 9.0))
        .show(ui, |ui| {
            ui.set_width(inner);
            // Two lines of text, not two paragraphs. The default vertical
            // spacing put ten points between the direction and its memo and
            // another ten under it, so a list of five payments was mostly
            // padding and only three rows fitted on screen at once.
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                // The same gap the widths were computed from. egui inserts
                // `item_spacing.x` between the three columns on top of their
                // own sizes, so arithmetic that ignores it is arithmetic that
                // overflows by two spacings.
                ui.spacing_mut().item_spacing.x = GAP;
                ui.allocate_ui_with_layout(
                    Vec2::new(ICON_W, 0.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new(icon).size(15.0).color(color));
                    },
                );

                ui.allocate_ui_with_layout(
                    Vec2::new(mid, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(mid);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(e.direction.label()).size(13.0).strong());
                            if e.failed {
                                badge(ui, "not completed", TEXT_DIM);
                            } else if e.is_pending() {
                                ui.horizontal(|ui| {
                                    dot(ui, WARN, true);
                                    ui.add_space(2.0);
                                    badge(ui, "pending", WARN);
                                });
                            }
                        });
                        let sub = if e.failed {
                            format!(
                                "Released after chain verification · {}",
                                ago(e.timestamp, now)
                            )
                        } else if e.memo.is_empty() {
                            match e.height {
                                Some(h) => format!("block {h} · {}", ago(e.timestamp, now)),
                                None => format!("not in a block yet · {}", ago(e.timestamp, now)),
                            }
                        } else {
                            e.memo.clone()
                        };
                        // Truncate rather than wrap: a long memo used to push
                        // the row taller and shove everything after it around.
                        ui.add(
                            egui::Label::new(RichText::new(sub).size(11.0).color(TEXT_DIM))
                                .truncate(),
                        );
                    },
                );

                ui.allocate_ui_with_layout(
                    Vec2::new(amount_w, 0.0),
                    egui::Layout::top_down(egui::Align::RIGHT),
                    |ui| {
                        ui.set_width(amount_w);
                        ui.label(
                            RichText::new(format!("{sign}{}", night(e.amount)))
                                .size(13.5)
                                .color(color)
                                .monospace(),
                        );
                        if e.fee > 0 {
                            ui.label(
                                RichText::new(format!("fee {}", night(e.fee)))
                                    .size(10.0)
                                    .color(TEXT_DIM),
                            );
                        }
                    },
                );
            });
        });
    ui.add_space(2.0);
}

// ------------------------------------------------------------------ send ---

/// Show a pasted payment request, and return it only if the owner applies it.
///
/// Returns `None` when the field holds anything other than a request — an
/// ordinary address goes straight to the validator above and never reaches
/// here. A request that cannot be paid is still *shown*, with the reason: a
/// wallet that merely refuses to understand a testnet request leaves its owner
/// guessing, and the guess they are most likely to make is that the address is
/// wrong.
/// Air: paying from, or for, a wallet that is never on a network.
///
/// One card for both sides of the gap, because the same Core runs on both
/// machines and which side you are depends only on which one has the node.
///
/// What is here: writing a request, reading one, signing it, and showing or
/// reading back the answer — as text you can copy, and as QR codes. What is
/// *not* here is a camera. Core cannot see one, so the return journey is a
/// paste or a file; the frames exist so a phone can read them, and the phone
/// side is not built either. That is stated on the card rather than left for
/// someone to discover with a transaction they cannot move.
fn air_card(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    use nightfall_wallet::air::{self, Intent, Signed};

    titled_card(ui, "Offline wallet (Air)", |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(
                "Keep the seed on a machine that has never been on a network. This side \
                 writes the request and hands the finished payment to the network; the \
                 offline side reads the request, checks it for itself, and signs. \
                 Nothing secret crosses.",
            )
            .size(12.0)
            .color(TEXT_DIM),
        );
        ui.add_space(GAP_XS);
        ui.label(
            RichText::new(
                "Core has no camera: the way back is the text below, or a file. The QR \
                 codes are for a phone to read, and the phone side does not exist yet.",
            )
            .size(11.5)
            .color(WARN),
        );

        divider(ui);

        // ---- this side is online: write a request, broadcast the answer ----
        kicker(ui, "THIS MACHINE HAS THE NODE");
        ui.add_space(GAP_XS);
        ui.label(
            RichText::new(
                "Fill in the recipient and amount above, then write a request for the \
                 offline wallet to sign.",
            )
            .size(12.0)
            .color(TEXT_DIM),
        );
        ui.add_space(GAP_SM);
        if ghost_button(ui, "Write a request from the form above").clicked() {
            app.air_error = None;
            app.air_note = None;
            match (
                Address::decode(app.send_to.trim()),
                parse_amount(&app.send_amount),
            ) {
                (Err(_), _) => {
                    app.air_error = Some("Enter a valid recipient address above first.".into())
                }
                (_, Err(problem)) => app.air_error = Some(problem),
                (Ok(to), Ok(amount)) => {
                    let intent = Intent {
                        network: app.network,
                        to,
                        amount_darks: amount,
                        fee_darks: app.send_fee,
                        tip_height: app.tip_height(),
                        nonce: air::new_nonce(),
                        // An hour. The fee was chosen for a chain height, and
                        // a height goes stale.
                        expires_unix: now_unix() + 3_600,
                    };
                    app.air_frames = air::frames(intent.to_text().as_bytes()).unwrap_or_default();
                    app.air_frame_at = 0;
                    app.air_pending = Some(intent);
                    app.air_note = Some(
                        "Request written. Show this to the offline wallet, then paste its \
                         answer below."
                            .into(),
                    );
                }
            }
        }

        if let Some(intent) = app.air_pending.clone() {
            ui.add_space(GAP_SM);
            kv(
                ui,
                "Waiting for",
                RichText::new(format!(
                    "{} to {}",
                    Amount(intent.amount_darks),
                    short_hex(&intent.to.encode())
                )),
            );
            ui.add_space(GAP_SM);
            if copyable(ui, &intent.to_text(), true) {
                app.toasts.success(ctx, "Request copied");
            }
        }

        ui.add_space(GAP_MD);
        field_label(ui, "The signed answer, or a request to sign", None);
        ui.add(
            egui::TextEdit::multiline(&mut app.air_input)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text("Paste a nightfall-air: package"),
        );
        ui.add_space(GAP_SM);

        match button_row(ui, &["Read this package", "Clear"], true) {
            Some(0) => {
                app.air_error = None;
                app.air_note = None;
                let text = app.air_input.trim().to_string();
                if let Ok(intent) = Intent::parse(&text) {
                    // A request arrived: this machine is the offline side.
                    match intent.check(app.network, now_unix()) {
                        Ok(()) => {
                            app.air_incoming = Some(intent);
                            app.air_note =
                                Some("Check what this asks for before signing it.".into());
                        }
                        Err(problem) => app.air_error = Some(problem.to_string()),
                    }
                } else {
                    match Signed::parse(&text) {
                        Err(problem) => app.air_error = Some(problem.to_string()),
                        Ok(signed) => match app.air_pending.clone() {
                            None => {
                                app.air_error = Some(
                                    "This is a signed payment, but this wallet did not ask \
                                     for it. Write the request here, so the answer can be \
                                     checked against it."
                                        .into(),
                                )
                            }
                            Some(intent) => {
                                let mut accepted = app.air_log.clone();
                                match intent.check(app.network, now_unix()).and_then(|_| {
                                    signed.accept(&intent, app.network, &mut accepted)
                                }) {
                                    Err(problem) => app.air_error = Some(problem.to_string()),
                                    Ok(()) => match broadcast(app, &signed.payload) {
                                        Ok(note) => {
                                            app.air_log = accepted;
                                            app.air_note = Some(note);
                                        }
                                        Err(problem) => app.air_error = Some(problem),
                                    },
                                }
                            }
                        },
                    }
                }
            }
            Some(1) => {
                app.air_input.clear();
                app.air_incoming = None;
                app.air_error = None;
                app.air_note = None;
            }
            _ => {}
        }

        // ---- this side is offline: read a request, sign it -----------------
        if let Some(intent) = app.air_incoming.clone() {
            ui.add_space(GAP_MD);
            divider(ui);
            kicker(ui, "THIS REQUEST, AS THIS WALLET READ IT");
            ui.add_space(GAP_XS);
            ui.label(
                RichText::new(
                    "Read from the package, not copied from a label somebody else wrote. \
                     What is signed is built from exactly these values.",
                )
                .size(11.5)
                .color(TEXT_DIM),
            );
            ui.add_space(GAP_SM);
            kv(
                ui,
                "Pays to",
                RichText::new(intent.to.encode()).monospace().size(11.5),
            );
            kv(
                ui,
                "Amount",
                RichText::new(format!("{}", Amount(intent.amount_darks))),
            );
            kv(
                ui,
                "Fee",
                RichText::new(format!("{}", Amount(intent.fee_darks))),
            );
            kv(ui, "Network", RichText::new(intent.network.as_str()));
            kv(
                ui,
                "Written at chain height",
                RichText::new(format_int(intent.tip_height)).monospace(),
            );
            ui.add_space(GAP_SM);
            if primary_button(ui, "Sign this payment", true).clicked() {
                app.air_error = None;
                app.air_note = None;
                let maturity = app.maturity();
                let built = app
                    .wallet
                    .lock()
                    .map(|mut w| w.prepare_air_payment(&intent, maturity));
                match built {
                    Err(_) => app.air_error = Some("The wallet is busy.".into()),
                    Ok(Err(problem)) => app.air_error = Some(problem.to_string()),
                    Ok(Ok(tx)) => match serde_json::to_vec(&tx) {
                        Err(problem) => app.air_error = Some(problem.to_string()),
                        Ok(payload) => {
                            let signed = Signed {
                                network: intent.network,
                                nonce: intent.nonce.clone(),
                                payload,
                            };
                            let text = signed.to_text();
                            match air::frames(text.as_bytes()) {
                                Err(problem) => app.air_error = Some(problem.to_string()),
                                Ok(cut) => {
                                    app.air_frames = cut;
                                    app.air_frame_at = 0;
                                    app.air_incoming = None;
                                    app.air_input = text;
                                    app.air_note = Some(
                                        "Signed. Carry this back to the machine with the \
                                         node — the text above, or the codes below."
                                            .into(),
                                    );
                                }
                            }
                        }
                    },
                }
            }
        }

        if let Some(note) = &app.air_note {
            ui.add_space(GAP_SM);
            ui.colored_label(SUCCESS, note);
        }
        if let Some(error) = &app.air_error {
            ui.add_space(GAP_SM);
            ui.colored_label(DANGER, error);
        }

        // ---- the frames ----------------------------------------------------
        if !app.air_frames.is_empty() {
            ui.add_space(GAP_MD);
            divider(ui);
            let total = app.air_frames.len();
            // One frame at a time, advanced on a clock. A still image of a
            // multi-frame transfer is not a transfer, so the count is shown
            // beside it: a person holding a phone needs to know whether they
            // are waiting for one code or thirty.
            let now = Instant::now();
            let due = app
                .air_last_tick
                .map(|t| now.duration_since(t) >= Duration::from_millis(450))
                .unwrap_or(true);
            if due && total > 1 {
                app.air_frame_at = (app.air_frame_at + 1) % total;
                app.air_last_tick = Some(now);
                ctx.request_repaint_after(Duration::from_millis(450));
            }
            let index = app.air_frame_at.min(total - 1);
            ui.horizontal(|ui| {
                kicker(ui, "SHOW THIS TO THE OTHER MACHINE");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(if total == 1 {
                            "one code".to_owned()
                        } else {
                            format!("code {} of {total}", index + 1)
                        })
                        .size(11.5)
                        .color(TEXT_DIM),
                    );
                });
            });
            ui.add_space(GAP_SM);
            ui.vertical_centered(|ui| {
                qr_code(ui, &app.air_frames[index], 224.0);
            });
        }
    });
}

/// Hand a foreign transaction to the node, and say what happened.
fn broadcast(app: &mut App, payload: &[u8]) -> Result<String, String> {
    let Some(node) = app.node.clone() else {
        return Err(
            "This machine has no node running. Start the node, then retry this same signed answer."
                .to_owned(),
        );
    };
    let tx: nightfall_ledger::Transaction = match serde_json::from_slice(payload) {
        Ok(tx) => tx,
        Err(problem) => {
            return Err(format!(
                "That is not a transaction this wallet can read: {problem}"
            ))
        }
    };
    match app
        .wallet
        .lock()
        .map(|mut w| w.broadcast_foreign(&node, tx))
    {
        Err(_) => Err("The wallet is busy.".to_owned()),
        Ok(Err(problem)) => Err(problem.to_string()),
        Ok(Ok(txid)) => {
            app.air_pending = None;
            app.air_frames.clear();
            Ok(format!(
                "Handed to the network. Transaction {}",
                short_hex(&txid)
            ))
        }
    }
}

/// A Proof Card: what a receipt establishes, and what it leaves open.
///
/// The three questions are kept visually apart because they are three
/// different strengths of claim, and the commonest way to be misled by a
/// receipt is to read a signed sentence as a settled payment. What is proven
/// comes first, what is not comes immediately after, and neither is a footnote.
///
/// The wording is [`nightfall_wallet::ReceiptProof`]'s, not this screen's, so
/// the desktop wallet and the command line cannot describe one document in two
/// ways.
pub fn proof_card(ui: &mut egui::Ui, proof: &nightfall_wallet::ReceiptProof) {
    use nightfall_wallet::ReceiptKind;

    let (label, tone) = match proof.kind {
        ReceiptKind::Received => ("Received", SUCCESS),
        ReceiptKind::Mined => ("Mined", SUCCESS),
        // A sent receipt is the signer's own account of a payment. It is not
        // worthless, and it is not proof of an amount; the colour says so
        // before any of the text is read.
        ReceiptKind::Sent => ("Sent — the signer's own account", WARN),
        ReceiptKind::Other => ("Unrecognised kind", DANGER),
    };
    ui.horizontal(|ui| {
        badge(ui, label, tone);
        if proof.version < nightfall_wallet::RECEIPT_VERSION {
            badge(ui, &format!("older format (v{})", proof.version), WARN);
        }
    });
    ui.add_space(10.0);

    // Monospace for the address, for the same reason as everywhere else: the
    // only defence against a swapped address is a person comparing characters.
    kv(
        ui,
        "Signed by",
        RichText::new(&proof.address).monospace().size(11.5),
    );
    kv(
        ui,
        "Amount",
        RichText::new(format!("{}", Amount(proof.amount_darks))).color(if proof.amount_proven {
            TEXT
        } else {
            WARN
        }),
    );
    if !proof.memo.is_empty() {
        kv(ui, "Memo", RichText::new(&proof.memo));
    }
    kv(ui, "Height", RichText::new(proof.height.to_string()));
    kv(
        ui,
        if proof.amount_proven {
            "Commitment"
        } else {
            "Transaction"
        },
        RichText::new(&proof.reference).monospace().size(11.0),
    );

    // The two halves as two blocks, not as one column of bullets. What a
    // receipt proves and what it leaves open are different kinds of statement,
    // and a reader who has to work out which paragraph is which will read the
    // reassuring one and stop.
    ui.add_space(GAP_MD);
    let tone = if proof.amount_proven { SUCCESS } else { WARN };
    // A framed block's own margins come out of the parent's width, so asking
    // for the full available width *inside* it adds them back and pushes the
    // block past its container. Take them off first.
    let inner = (ui.available_width() - 28.0).max(80.0);
    egui::Frame::none()
        .fill(glass_alert(tone))
        .stroke(Stroke::NONE)
        .rounding(Rounding::same(ROUND_SM))
        .inner_margin(egui::Margin::symmetric(14.0, 12.0))
        .show(ui, |ui| {
            ui.set_width(inner);
            kicker(ui, "WHAT THIS PROVES");
            ui.add_space(GAP_XS);
            ui.colored_label(tone, proof.summary());
        });

    ui.add_space(GAP_SM);
    egui::Frame::none()
        .fill(glass_inner())
        .stroke(Stroke::NONE)
        .rounding(Rounding::same(ROUND_SM))
        .inner_margin(egui::Margin::symmetric(14.0, 12.0))
        .show(ui, |ui| {
            ui.set_width(inner);
            kicker(ui, "WHAT IT DOES NOT");
            ui.add_space(GAP_XS);
            // One label, not a dash beside a label: a horizontal layout does
            // not wrap its children, so the long v1 warning ran straight off
            // the right edge of the card. The dash goes in the string.
            for line in proof.not_established() {
                ui.label(
                    RichText::new(format!("—  {line}"))
                        .color(TEXT_DIM)
                        .size(12.5),
                );
                ui.add_space(GAP_XS);
            }
        });
}

/// Verify a pasted receipt and remember the answer.
///
/// Kept out of the rendering so the card can be shown for a receipt this
/// wallet just produced as well as one that arrived from somebody else.
pub fn check_receipt(app: &mut App) {
    let text = app.proof_input.trim();
    if text.is_empty() {
        app.proof_result = None;
        return;
    }
    app.proof_result = Some(
        serde_json::from_str::<nightfall_wallet::PaymentReceipt>(text)
            .map_err(|e| format!("This is not a receipt this wallet can read: {e}"))
            .and_then(|receipt| {
                nightfall_wallet::verify_receipt(&receipt).map_err(|e| e.to_string())
            }),
    );
}

pub fn payment_request_card(
    ui: &mut egui::Ui,
    field: &str,
    network: NetworkId,
) -> Option<PaymentRequest> {
    let text = field.trim();
    // Cheap gate: only text that claims to be a request gets parsed at all.
    if !PaymentRequest::is_candidate(text) {
        return None;
    }

    let mut applied = None;
    divider(ui);
    ui.label(RichText::new("Payment request").size(11.0).color(TEXT_DIM));
    ui.add_space(6.0);

    match PaymentRequest::parse(text) {
        Err(error) => {
            ui.colored_label(DANGER, error.to_string());
        }
        Ok(request) => {
            let payable = request.require_network(network);
            // Monospace, because the only defence against a swapped address is a
            // person comparing it character by character.
            kv(
                ui,
                "Pays to",
                RichText::new(request.address.encode())
                    .monospace()
                    .size(11.5),
            );
            kv(ui, "Amount", RichText::new(request.amount_text()));
            if !request.memo.is_empty() {
                kv(ui, "Memo", RichText::new(&request.memo));
            }
            if !request.invoice.is_empty() {
                kv(ui, "Their reference", RichText::new(&request.invoice));
            }
            kv(ui, "Network", RichText::new(request.network.as_str()));
            if let Some(deadline) = request.expires_unix {
                kv(
                    ui,
                    "Payee deadline",
                    RichText::new(deadline_text(deadline, now_unix())),
                );
            }

            if let Err(error) = &payable {
                ui.add_space(6.0);
                ui.colored_label(DANGER, error.to_string());
            } else {
                // Shown, never enforced. A payment made after a payee's own
                // deadline is perfectly valid on the chain; whether they still
                // honour it is between the two of them, and saying otherwise
                // would be inventing a consensus rule that does not exist.
                if request.is_expired(now_unix()) {
                    ui.add_space(6.0);
                    ui.colored_label(
                        WARN,
                        "The payee's own deadline for this request has passed. The \
                         chain does not care and the payment would still go through — \
                         but they may no longer treat it as settling this invoice. \
                         Ask before paying.",
                    );
                }
                ui.add_space(8.0);
                if primary_button(ui, "Use this request", true).clicked() {
                    applied = Some(request);
                }
                ui.label(
                    RichText::new("Fills in the address and amount below. Nothing is sent yet.")
                        .size(11.0)
                        .color(TEXT_DIM),
                );
            }
        }
    }
    applied
}

pub fn send(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    // The confirmation owns the payment until it is accepted or dismissed;
    // navigating to another tool must not leave an invisible modal pending.
    let mut mode = 0;
    ui.add_enabled_ui(!app.send_confirm, |ui| {
        mode = workspace_switch(ui, "send", &["Payment", "Offline signing · Air"]);
    });
    if mode == 1 && !app.send_confirm {
        titled_card(ui, "Prepare an offline payment", |ui| {
            field_label(ui, "Recipient address", None);
            ui.add(
                egui::TextEdit::multiline(&mut app.send_to)
                    .margin(FIELD_MARGIN)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("nf1…"),
            );
            ui.add_space(GAP_SM);
            field_label(ui, "Amount in NIGHT", None);
            ui.add(
                egui::TextEdit::singleline(&mut app.send_amount)
                    .margin(FIELD_MARGIN)
                    .desired_width(f32::INFINITY)
                    .hint_text("0.00000000"),
            );
            ui.add_space(GAP_SM);
            kv(
                ui,
                "Fixed fee · NIGHT",
                RichText::new(night(DEFAULT_FEE_DARKS)).monospace(),
            );
            ui.label(RichText::new("Air does not include a memo. Confirm the full recipient address on the offline machine before signing.").size(11.5).color(TEXT_DIM));
        });
        app.send_fee = DEFAULT_FEE_DARKS;
        ui.add_space(GAP_MD);
        air_card(app, ui, ctx);
        return;
    }
    let tip = app.tip_height();
    let maturity = app.maturity();
    let balances = app
        .wallet
        .lock()
        .map(|w| w.balances(tip, maturity))
        .unwrap_or_default();
    let own_address = app
        .wallet
        .lock()
        .map(|w| w.address_string())
        .unwrap_or_default();

    // Three cards and a summary, rather than one long column.
    //
    // Everything used to live in a single card: address, book, amount, memo,
    // fee, button, stacked with blank space between them. Nothing said which
    // parts belonged together, so the form had to be read top to bottom every
    // time. The grouping here is the same one the user already has in their
    // head — who, how much, what it costs — and the summary at the end states
    // the consequence before the irreversible button.
    ui.add_enabled_ui(!app.send_confirm, |ui| {
        let mut addr_state = None;

        titled_card(ui, "Recipient", |ui| {
            ui.set_width(ui.available_width());

            field_label(ui, "Address or payment request", None);
            ui.add(
                egui::TextEdit::multiline(&mut app.send_to)
                    .margin(FIELD_MARGIN)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("nf1… or a Nightfall payment link"),
            );

            // Live validation — a wrong address must never reach a signature.
            // Untouched by the redesign: this is the check that stands between a
            // typo and a payment that cannot come back.
            let trimmed = app.send_to.trim().to_string();
            addr_state = if trimmed.is_empty() || PaymentRequest::is_candidate(&trimmed) {
                None
            } else if trimmed == own_address {
                Some(Err("This is your own address".to_string()))
            } else {
                Some(Address::decode(&trimmed).map_err(|e| e.to_string()))
            };

            ui.add_space(5.0);
            match &addr_state {
                None => {
                    ui.label(
                        RichText::new(
                            "Paste an address, nightfall: request or HTTPS payment link.",
                        )
                        .size(11.0)
                        .color(TEXT_DIM),
                    );
                }
                Some(Ok(a)) => {
                    ui.horizontal(|ui| {
                        dot(ui, SUCCESS, false);
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(format!("Valid address · {}", a.short()))
                                .size(11.0)
                                .color(SUCCESS),
                        );
                    });
                }
                Some(Err(e)) => {
                    ui.horizontal(|ui| {
                        dot(ui, DANGER, false);
                        ui.add_space(3.0);
                        ui.label(RichText::new(e).size(11.0).color(DANGER));
                    });
                }
            }

            // A pasted payment request is read here and applied only when
            // the owner presses the button.
            //
            // Nothing fills itself in. A request is someone else's
            // statement of what they want, and the gap between reading it
            // and acting on it is where a person gets to notice that the
            // address is not the one they expected.
            if let Some(applied) = payment_request_card(ui, &app.send_to, app.network) {
                app.send_to = applied.address.encode();
                if let Some(darks) = applied.amount_darks {
                    app.send_amount = Amount(darks).decimal_string();
                }
                if !applied.memo.is_empty() {
                    app.send_memo = applied.memo.clone();
                }
            }

            if !app.address_book.entries.is_empty() {
                divider(ui);
                ui.label(RichText::new("Address book").size(11.0).color(TEXT_DIM));
                ui.add_space(6.0);
                let picks: Vec<(String, String)> = app
                    .address_book
                    .entries
                    .iter()
                    .map(|e| (e.name.clone(), e.address.clone()))
                    .collect();
                ui.horizontal_wrapped(|ui| {
                    for (name, addr) in picks {
                        let label: String = name.chars().take(40).collect();
                        if ghost_button(ui, &label).on_hover_text(&addr).clicked() {
                            app.send_to = addr;
                        }
                    }
                });
            }
        });

        ui.add_space(14.0);

        let mut amount_state = parse_amount(&app.send_amount);

        titled_card(ui, "Amount", |ui| {
            ui.set_width(ui.available_width());

            // The MAX button and the available balance belong to the amount
            // field, so they sit on its label row instead of floating above it.
            ui.horizontal(|ui| {
                ui.label(RichText::new("NIGHT to send").size(12.0).color(TEXT_DIM));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("MAX").size(10.5).color(ACCENT_HI))
                                .fill(glass_inner())
                                .stroke(Stroke::NONE)
                                .rounding(Rounding::same(999.0)),
                        )
                        .on_hover_text("Send everything, minus the fee")
                        .clicked()
                    {
                        let max = balances.available.saturating_sub(app.send_fee);
                        app.send_amount = amount_field_text(max);
                    }
                    ui.label(
                        RichText::new(format!("Available {}", night(balances.available)))
                            .size(11.0)
                            .color(TEXT_DIM),
                    );
                });
            });
            ui.add_space(5.0);
            ui.add(
                egui::TextEdit::singleline(&mut app.send_amount)
                    .margin(FIELD_MARGIN)
                    .desired_width(f32::INFINITY)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("0.00000000"),
            );

            amount_state = parse_amount(&app.send_amount);
            ui.add_space(4.0);
            // Only errors live here now. "Total debit" used to sit under the
            // field, competing with the memo and the fee for the same glance;
            // it belongs in the summary, where the reader is deciding.
            let amount_error = match &amount_state {
                Ok(darks) => {
                    let total = darks.saturating_add(app.send_fee);
                    (total > balances.available)
                        .then(|| format!("Not enough — {} needed including fee", night(total)))
                }
                Err(_) if app.send_amount.trim().is_empty() => None,
                Err(e) => Some(e.clone()),
            };
            message_slot(ui, |ui| {
                if let Some(msg) = &amount_error {
                    dot(ui, DANGER, false);
                    ui.add_space(3.0);
                    ui.label(RichText::new(msg).size(11.0).color(DANGER));
                }
            });

            divider(ui);

            // Memo
            field_label(
                ui,
                "Memo",
                Some(
                    RichText::new(format!("{}/64", app.send_memo.len()))
                        .size(10.5)
                        .color(TEXT_DIM),
                ),
            );
            ui.add(
                egui::TextEdit::singleline(&mut app.send_memo)
                    .margin(FIELD_MARGIN)
                    .desired_width(f32::INFINITY)
                    .char_limit(64)
                    .hint_text("optional"),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new("Encrypted. Only the recipient can read it.")
                    .size(10.5)
                    .color(TEXT_DIM),
            );
        });

        ui.add_space(14.0);

        // There is one fee, and it was never a choice.
        //
        // This card offered Economy, Standard and Priority. Nothing in the
        // protocol tells them apart: the fee is burned rather than paid to a
        // miner, and no part of the node orders the mempool by it. So
        // "Priority" promised faster confirmation that nothing delivers, and
        // "Economy" invited paying a tenth for exactly the same service —
        // three buttons where the phone wallet and the command line each show
        // one number. A choice that changes nothing is worse than no choice:
        // it makes people think they got it wrong when a payment is slow.
        app.send_fee = DEFAULT_FEE_DARKS;

        // --- what is about to happen -------------------------------------------
        //
        // The numbers that decide the payment, gathered in one recessed block
        // immediately above the button that commits it. Previously the total sat
        // three fields further up, next to the amount, and the button sat alone
        // under the fee chips — so the last thing read before pressing was the
        // burn note, not the sum leaving the wallet.
        let ready = matches!(addr_state, Some(Ok(_)))
            && amount_state
                .as_ref()
                .map(|d| d.saturating_add(app.send_fee) <= balances.available)
                .unwrap_or(false)
            && !app.send_busy
            && app.wallet_sync_error.is_none();

        card(ui, |ui| {
            ui.set_width(ui.available_width());
            let amount = amount_state.as_ref().copied().unwrap_or(0);
            let total = amount.saturating_add(app.send_fee);

            well(ui, |ui| {
                summary_row(ui, "Amount", RichText::new(night(amount)), false);
                ui.add_space(6.0);
                summary_row(
                    ui,
                    "Fee (burned)",
                    RichText::new(night(app.send_fee)).color(WARN),
                    false,
                );
                ui.add_space(16.0);
                summary_row(
                    ui,
                    "Leaves your wallet",
                    RichText::new(night(total)).strong().size(15.0),
                    true,
                );
                if let Some(Ok(a)) = &addr_state {
                    ui.add_space(6.0);
                    summary_row(
                        ui,
                        "To",
                        RichText::new(a.short()).color(TEXT_DIM).size(12.0),
                        false,
                    );
                }
            });

            ui.add_space(8.0);
            ui.label(
                RichText::new("The fee is fixed and destroyed, not paid to a miner. 100% burn.")
                    .size(10.5)
                    .color(TEXT_DIM),
            );

            ui.add_space(14.0);
            if !ready {
                let reason = if app.send_busy {
                    "A payment is already being prepared."
                } else if app.wallet_sync_error.is_some() {
                    "Updating your wallet in the background…"
                } else if !matches!(addr_state, Some(Ok(_))) {
                    "Enter a valid recipient address to continue."
                } else if amount_state.is_err() {
                    "Enter a valid amount to continue."
                } else {
                    "The amount and fee must fit your available balance."
                };
                ui.label(RichText::new(reason).size(11.5).color(TEXT_DIM));
                ui.add_space(GAP_SM);
            }
            if primary_button(ui, "Review payment", ready).clicked() {
                app.send_confirm = true;
            }
        });
    });

    // --- confirmation modal ---
    if app.send_confirm {
        let amount = parse_amount(&app.send_amount).unwrap_or(0);
        let mut do_send = false;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));

        egui::Window::new("Confirm payment")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                egui::Frame::none()
                    .fill(glass_surface())
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(ROUND))
                    .inner_margin(egui::Margin::same(24.0))
                    .shadow(egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 12.0),
                        blur: 40.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(180),
                    }),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.label(
                    RichText::new("You are about to send")
                        .size(12.0)
                        .color(TEXT_DIM),
                );
                ui.add_space(4.0);
                ui.label(RichText::new(night(amount)).size(36.0).strong());
                ui.label(RichText::new("NIGHT").size(14.0).color(TEXT_DIM).strong());
                ui.add_space(16.0);
                field_label(ui, "Recipient — compare every character", None);
                well(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(app.send_to.trim()).monospace().size(12.5))
                            .wrap(),
                    );
                });
                ui.add_space(8.0);
                kv(
                    ui,
                    "Fee (burned)",
                    RichText::new(night(app.send_fee)).monospace().color(WARN),
                );
                kv(
                    ui,
                    "Leaves your wallet",
                    RichText::new(night(amount.saturating_add(app.send_fee)))
                        .monospace()
                        .strong()
                        .size(15.0),
                );
                if !app.send_memo.trim().is_empty() {
                    kv(ui, "Memo", RichText::new(app.send_memo.trim()));
                }

                ui.add_space(14.0);
                egui::Frame::none()
                    .fill(glass_alert(WARN))
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(ROUND_SM))
                    .inner_margin(egui::Margin::same(12.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(
                                "Payments cannot be reversed. Check the address once more.",
                            )
                            .size(12.0)
                            .color(WARN),
                        );
                    });

                ui.add_space(18.0);
                // The last step is a gesture rather than a click: a payment
                // cannot be undone, and a slide cannot happen by accident.
                // It does exactly what the "Send now" button did.
                if crate::fx::slide_to_confirm(
                    ui,
                    "send-payment",
                    "Slide to send",
                    !app.send_busy && app.wallet_sync_error.is_none(),
                ) {
                    do_send = true;
                }
                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    if ghost_button(ui, "Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if cancel {
            app.send_confirm = false;
        }
        if do_send {
            app.do_send(ctx);
        }
    }
}

// --------------------------------------------------------------- receive ---

pub fn receive(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let address = app
        .wallet
        .lock()
        .map(|w| w.address_string())
        .unwrap_or_default();

    if workspace_switch(ui, "receive", &["Receive NIGHT", "Invoices · Counter"]) == 1 {
        counter_card(app, ui, ctx, &address);
        return;
    }

    let (scanned, outputs) = app
        .wallet
        .lock()
        .map(|w| (w.scanned_to(), w.outputs().len()))
        .unwrap_or_default();
    let tip = app.tip_height();

    // Two columns, because one narrow card against the left edge left two
    // thirds of the window empty. The right column is not filler: everything
    // in it is a question someone actually asks while waiting for a payment —
    // has the wallet caught up, and can I hand this address out twice.
    two_columns(
        ui,
        380.0,
        |ui| {
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    qr_code(ui, &address, 240.0);
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new("Scan to receive NIGHT")
                            .size(12.5)
                            .color(TEXT_DIM),
                    );
                });

                divider(ui);
                field_label(ui, "Your address", None);
                if copyable(ui, &address, true) {
                    app.toasts.success(ctx, "Address copied");
                }
                ui.add_space(10.0);
                if primary_button(ui, "Copy address", !address.is_empty()).clicked() {
                    ui.ctx().copy_text(address.clone());
                    app.toasts.success(ctx, "Address copied");
                }
            });
        },
        |ui| {
            titled_card(ui, "Safe to reuse", |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    dot(ui, SUCCESS, false);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Hand this address out as often as you like")
                            .size(12.5)
                            .color(SUCCESS)
                            .strong(),
                    );
                });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Every payment creates a fresh one-time key on chain. Two payments to \
                         this address do not publish the shared receiving address. Keep in mind \
                         that a sender still knows the payments they made to you.",
                    )
                    .size(11.5)
                    .color(TEXT_DIM),
                );
            });

            ui.add_space(14.0);

            titled_card(ui, "Receiving status", |ui| {
                ui.set_width(ui.available_width());
                data_row(
                    ui,
                    "Chain tip",
                    RichText::new(format_int(tip)).monospace(),
                    false,
                );
                data_row(
                    ui,
                    "Wallet scanned to",
                    RichText::new(format_int(scanned))
                        .monospace()
                        .color(if scanned + 2 >= tip { SUCCESS } else { WARN }),
                    false,
                );
                data_row(
                    ui,
                    "Outputs found",
                    RichText::new(format_int(outputs as u64)).monospace(),
                    true,
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(if scanned + 2 >= tip {
                        "The wallet is level with the chain. A payment shows up as soon as \
                         it is in a block."
                    } else {
                        "The wallet is still reading older blocks. A payment that has already \
                         arrived will appear once the scan catches up — nothing is lost."
                    })
                    .size(11.0)
                    .color(TEXT_DIM),
                );
            });
        },
    );
}

fn deadline_text(deadline: u64, now: u64) -> String {
    if deadline <= now {
        "Deadline passed · late payments still count".to_owned()
    } else {
        let seconds = deadline - now;
        format!(
            "Deadline in {}h {}m {}s · payee policy",
            seconds / 3600,
            seconds % 3600 / 60,
            seconds % 60
        )
    }
}

/// One invoice as the till shows it.
///
/// Separate from the card so it can be measured at every width with content
/// that is actually long — the candidate warning is the longest thing this
/// screen can say, and it is the sentence that must never be pushed off.
pub fn invoice_row(
    ui: &mut egui::Ui,
    invoice: &nightfall_wallet::counter::Invoice,
    state: &nightfall_wallet::counter::InvoiceStatus,
) {
    use nightfall_wallet::counter::InvoiceState;

    ui.horizontal_wrapped(|ui| {
        let tone = match state.state {
            InvoiceState::Paid { late: false } => SUCCESS,
            InvoiceState::Paid { late: true } | InvoiceState::Overpaid { .. } => WARN,
            InvoiceState::Closed => TEXT_DIM,
            InvoiceState::Open => TEXT_FAINT,
            InvoiceState::Underpaid { .. } | InvoiceState::Expired => DANGER,
        };
        badge(ui, &state.headline(), tone);
        ui.label(RichText::new(&invoice.reference).monospace().size(12.0));
        ui.label(
            RichText::new(match invoice.amount_darks {
                Some(darks) => format!("{}", Amount(darks)),
                None => "any amount".to_owned(),
            })
            .size(12.0),
        );
        if !invoice.description.is_empty() {
            ui.label(
                RichText::new(&invoice.description)
                    .size(12.0)
                    .color(TEXT_DIM),
            );
        }
    });
    if let Some(deadline) = invoice.expires_unix {
        ui.label(
            RichText::new(deadline_text(deadline, now_unix()))
                .size(11.0)
                .color(TEXT_DIM),
        );
    }
    if let Some(note) = &invoice.closed_note {
        ui.label(
            RichText::new(format!("Closed by you: {note}"))
                .size(11.0)
                .color(TEXT_DIM),
        );
    }
    // Candidates are the honest part of this screen: money that arrived for
    // the right figure without saying what it was for. Named, counted, and
    // applied to nothing.
    if !state.candidates.is_empty() {
        let n = state.candidates.len();
        ui.label(
            RichText::new(if n == 1 {
                "One payment for this amount arrived without quoting the reference. \
                 It has not been applied to anything — check it in Activity before \
                 treating this as paid."
                    .to_owned()
            } else {
                format!(
                    "{n} payments for this amount arrived without quoting the \
                     reference. They have not been applied to anything — check them \
                     in Activity before treating this as paid."
                )
            })
            .size(11.0)
            .color(WARN),
        );
    }
}

/// Whether a settled invoice is deep enough to hand over the goods.
///
/// "Paid" says the right payment arrived. This line says how likely it is to
/// stay arrived: a payment one block deep can still be removed by a
/// reorganisation, and a till that shows only "Paid" invites the merchant to
/// ship at exactly that moment. Silent for invoices nothing has settled.
pub fn settlement_line(
    ui: &mut egui::Ui,
    state: &nightfall_wallet::counter::InvoiceStatus,
    tip_height: u64,
) {
    settlement_line_with_policy(
        ui,
        state,
        tip_height,
        nightfall_wallet::counter::DEFAULT_CONFIRMATIONS,
    );
}
fn settlement_line_with_policy(
    ui: &mut egui::Ui,
    state: &nightfall_wallet::counter::InvoiceStatus,
    tip_height: u64,
    need: u64,
) {
    use nightfall_wallet::counter::{settlement, Settlement};
    let settled = settlement(state, tip_height, need);
    let tone = match settled {
        Settlement::NotPaid | Settlement::ClosedByHand => return,
        Settlement::Confirmed => SUCCESS,
        Settlement::Unconfirmed | Settlement::Confirming { .. } => WARN,
    };
    ui.label(RichText::new(settled.headline()).size(11.0).color(tone));
}

/// The till: invoices this wallet asked to be paid, and where each one stands.
///
/// Matching lives in `nightfall_wallet::counter` and the rule it enforces is
/// worth repeating here, because this screen is where it would be tempting to
/// relax it: an invoice is never settled by an amount. A payment settles an
/// invoice only when it quotes that invoice's reference. Anything else is
/// shown as a candidate and left for the merchant to decide, because a till
/// that guesses will one day ask a customer to pay twice.
fn counter_card(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context, address: &str) {
    use nightfall_wallet::counter::Invoice;

    let now = now_unix();
    let till = app.wallet.lock().map(|w| w.till(now)).unwrap_or_default();

    titled_card(ui, "Create an invoice", |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            RichText::new(
                "Give each payment a unique reference. Counter matches that reference in \
                 the payment memo — equal amounts alone never settle an invoice.",
            )
            .size(12.0)
            .color(TEXT_DIM),
        );

        divider(ui);
        // Three fields on one line, sharing the width and sitting on the same
        // baseline. They were three fixed-width columns inside a wrapping row,
        // which gave each one a different top edge — the labels stepped
        // downwards across the form and nothing lined up with anything.
        let columns: [(&str, &str, &mut String); 3] = [
            ("Reference", "A-17", &mut app.till_reference),
            ("Amount in NIGHT", "1.50", &mut app.till_amount),
            ("What for", "Two coffees", &mut app.till_description),
        ];
        let gap = GAP_SM;
        let each = ((ui.available_width() - gap * 2.0) / 3.0).max(120.0);
        ui.horizontal_top(|ui| {
            // egui inserts `item_spacing.x` between items on top of anything
            // added by hand. Adding a gap as well made the row exactly two
            // spacings wider than the space it was given — which the layout
            // test caught as a 20-point overflow at 620 points.
            ui.spacing_mut().item_spacing.x = 0.0;
            for (index, (label, hint, value)) in columns.into_iter().enumerate() {
                if index > 0 {
                    ui.add_space(gap);
                }
                ui.allocate_ui_with_layout(
                    Vec2::new(each, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(each);
                        ui.label(RichText::new(label).size(11.5).color(TEXT_DIM));
                        ui.add_space(5.0);
                        ui.add(
                            egui::TextEdit::singleline(value)
                                .desired_width(f32::INFINITY)
                                .margin(egui::Margin::symmetric(12.0, 9.0))
                                .hint_text(RichText::new(hint).color(TEXT_DIM)),
                        );
                    },
                );
            }
        });
        ui.add_space(GAP_MD);
        ui.horizontal_wrapped(|ui| {
            ui.label("Confirmation policy");
            if ui
                .add(egui::DragValue::new(&mut app.till_confirmations).range(1..=10000))
                .changed()
            {
                if let Err(problem) = std::fs::write(
                    app.datadir.join("till-confirmations"),
                    app.till_confirmations.to_string(),
                ) {
                    app.toasts.error(
                        ctx,
                        format!("Could not save confirmation policy: {problem}"),
                    );
                }
            }
            egui::ComboBox::from_id_salt("invoice-expiry")
                .selected_text(if app.till_expiry_hours == 0 {
                    "No deadline".to_owned()
                } else {
                    match app.till_expiry_hours {
                        1 => "1 hour".to_owned(),
                        168 => "7 days".to_owned(),
                        n => format!("{n} hours"),
                    }
                })
                .show_ui(ui, |ui| {
                    for (hours, label) in [
                        (0, "No deadline"),
                        (1, "1 hour"),
                        (24, "24 hours"),
                        (168, "7 days"),
                    ] {
                        ui.selectable_value(&mut app.till_expiry_hours, hours, label);
                    }
                });
        });
        ui.label(
            RichText::new(
                "Confirmation thresholds do not remove reorg risk. Late payments still count.",
            )
            .size(11.0)
            .color(TEXT_DIM),
        );
        ui.add_space(GAP_MD);
        if primary_button(ui, "Add invoice", true).clicked() {
            let amount = app.till_amount.trim();
            let parsed = if amount.is_empty() {
                Ok(None)
            } else {
                parse_amount(amount).map(Some)
            };
            match parsed {
                Err(problem) => app.toasts.error(ctx, problem),
                Ok(amount_darks) => {
                    let invoice = Invoice {
                        reference: app.till_reference.clone(),
                        amount_darks,
                        description: app.till_description.clone(),
                        created_unix: now,
                        expires_unix: (app.till_expiry_hours > 0)
                            .then(|| now.saturating_add(app.till_expiry_hours * 3600)),
                        closed_note: None,
                    };
                    let added = app
                        .wallet
                        .lock()
                        .map(|mut w| w.add_invoice(invoice))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("wallet is busy")));
                    match added {
                        Ok(()) => {
                            app.till_reference.clear();
                            app.till_amount.clear();
                            app.till_description.clear();
                            app.toasts.success(ctx, "Invoice added");
                        }
                        Err(problem) => app.toasts.error(ctx, problem.to_string()),
                    }
                }
            }
        }

        if till.is_empty() {
            divider(ui);
            empty_state(ui, "Your invoices will appear here", "Add a reference and an optional amount, then share its payment request. A blank amount lets the payer choose.");
            return;
        }

        divider(ui);
        let takings = nightfall_wallet::counter::confirmed_takings_darks(
            till.iter().map(|(_, status)| status),
            app.tip_height(),
            app.till_confirmations,
        );
        kv(
            ui,
            "Taken in (confirmation threshold met)",
            RichText::new(format!("{}", Amount(takings))).color(SUCCESS),
        );
        ui.add_space(8.0);

        let mut close: Option<String> = None;
        let mut remove: Option<String> = None;
        let remove_id = egui::Id::new("counter-confirm-remove");
        for (invoice, state) in &till {
            hairline(ui);
            ui.add_space(6.0);
            invoice_row(ui, invoice, state);
            if app.till_confirmations == nightfall_wallet::counter::DEFAULT_CONFIRMATIONS {
                settlement_line(ui, state, app.tip_height());
            } else {
                settlement_line_with_policy(ui, state, app.tip_height(), app.till_confirmations);
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ghost_button(ui, "Copy request").clicked() {
                    let request = nightfall_wallet::counter::request_for(
                        invoice,
                        match Address::decode(address) {
                            Ok(a) => a,
                            Err(_) => return,
                        },
                        app.network,
                    );
                    ctx.copy_text(request.to_uri());
                    app.toasts
                        .success(ctx, "Request copied — it carries this invoice's reference");
                }
                if ghost_button(ui, "Copy payment link").clicked() {
                    if let Ok(to) = Address::decode(address) {
                        let request =
                            nightfall_wallet::counter::request_for(invoice, to, app.network);
                        ctx.copy_text(request.to_share_link());
                        app.toasts.success(
                            ctx,
                            "Payment link copied — share only with the intended payer",
                        );
                    }
                }
                if invoice.closed_note.is_none() && ghost_button(ui, "Close by hand").clicked() {
                    close = Some(invoice.reference.clone());
                }
                if ghost_button(ui, "Remove").clicked() {
                    ctx.data_mut(|data| data.insert_temp(remove_id, invoice.reference.clone()));
                }
            });
            if ctx
                .data(|data| data.get_temp::<String>(remove_id))
                .as_deref()
                == Some(invoice.reference.as_str())
            {
                ui.add_space(GAP_SM);
                inset_note(ui, WARN, |ui| {
                    ui.label(
                        RichText::new("Remove this invoice from Counter?")
                            .strong()
                            .color(WARN),
                    );
                    ui.label(RichText::new("This removes the local reference and its accounting record, not a payment on the chain. Keep a backup if you need this record later.").size(11.5).color(TEXT_DIM));
                    ui.add_space(GAP_SM);
                    match button_row(ui, &["Keep invoice", "Remove invoice"], true) {
                        Some(0) => {
                            ctx.data_mut(|data| data.remove::<String>(remove_id));
                        }
                        Some(1) => {
                            remove = Some(invoice.reference.clone());
                            ctx.data_mut(|data| data.remove::<String>(remove_id));
                        }
                        _ => {}
                    }
                });
            }
            ui.add_space(4.0);
        }

        if let Some(reference) = close {
            let done = app
                .wallet
                .lock()
                .map(|mut w| w.close_invoice(&reference, "closed at the counter"))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("wallet is busy")));
            match done {
                Ok(()) => app
                    .toasts
                    .success(ctx, "Invoice closed — no payment was invented"),
                Err(problem) => app.toasts.error(ctx, problem.to_string()),
            }
        }
        if let Some(reference) = remove {
            let done = app
                .wallet
                .lock()
                .map(|mut w| w.remove_invoice(&reference))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("wallet is busy")));
            if let Err(problem) = done {
                app.toasts.error(ctx, problem.to_string());
            }
        }
    });
}

// -------------------------------------------------------------- activity ---

/// Optional details in Activity, never a reorg alert or an automatic popup.
pub fn withheld_notice(
    ui: &mut egui::Ui,
    entries: &[nightfall_wallet::HistoryEntry],
    _now: u64,
) -> bool {
    let count = entries
        .iter()
        .filter(|entry| entry.direction == Direction::Sent && entry.needs_owner_decision())
        .count();
    if count == 0 {
        return false;
    }
    let mut connection = false;
    egui::CollapsingHeader::new(format!("{count} saved payment(s) awaiting confirmation"))
        .default_open(false).show(ui, |ui| {
            ui.label("These saved payments remain reserved. Wallet history updates automatically. A retry below sends the original transaction once and never creates another payment.");
            connection = ghost_button(ui, "Connection details").clicked();
        });
    ui.add_space(8.0);
    connection
}

pub fn activity(app: &mut App, ui: &mut egui::Ui) {
    if workspace_switch(ui, "activity", &["Transactions", "Proof Cards"]) == 1 {
        proof_workspace(app, ui);
        return;
    }
    let entries: Vec<_> = app
        .wallet
        .lock()
        .map(|w| w.history().to_vec())
        .unwrap_or_default();

    // A running total across the whole history, above the list.
    //
    // With no transactions this page was a filter box and one empty card on an
    // otherwise blank screen. With transactions it was a list that never
    // answered the first question anyone has about a list of payments: how
    // much, in total, in each direction. Both are fixed by the same strip, and
    // it is computed from the same entries the list draws, so it cannot
    // disagree with them.
    let (mut got, mut paid, mut mined, mut burned) = (0u64, 0u64, 0u64, 0u64);
    for e in &entries {
        match e.direction {
            Direction::Received => got = got.saturating_add(e.amount),
            Direction::Mined => mined = mined.saturating_add(e.amount),
            Direction::Sent => {
                paid = paid.saturating_add(e.amount);
                burned = burned.saturating_add(e.fee);
            }
        }
    }

    card(ui, |ui| {
        ui.set_width(ui.available_width());
        metric_grid(
            ui,
            &[
                ("RECEIVED · NIGHT", night_compact(got), SUCCESS),
                ("MINED · NIGHT", night_compact(mined), ACCENT_HI),
                ("SENT · NIGHT", night_compact(paid), TEXT),
                ("FEES · NIGHT", night_compact(burned), WARN),
            ],
            false,
        );
    });
    ui.add_space(14.0);

    field_label(ui, "Find a transaction", None);
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut app.activity_filter)
                .margin(FIELD_MARGIN)
                .desired_width((ui.available_width() - 120.0).max(180.0) - FIELD_MARGIN.sum().x)
                .hint_text("Filter by memo, direction or txid"),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{} entries", entries.len()))
                    .size(11.5)
                    .color(TEXT_DIM),
            );
        });
    });
    ui.add_space(12.0);

    // Absence from our scanned chain does not prove network-wide rejection.
    // Never advise paying twice or abandoning reservations from elapsed time.
    let now_for_stuck = now_unix();
    const STUCK_AFTER_SECS: u64 = 30 * 60;

    if withheld_notice(ui, &entries, now_for_stuck) {
        app.view = View::Network;
    }
    let retryable: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry.needs_owner_decision()
                && entry.direction == Direction::Sent
                && entry.memo != "swap-lock"
                && entry.raw.is_some()
        })
        .collect();
    if !retryable.is_empty() {
        egui::CollapsingHeader::new("Review withheld payments").show(ui, |ui| {
            ui.label("Retrying broadcasts the original saved transaction once. It creates no new payment and keeps the inputs reserved. Only retry if you still intend to pay the original recipient.");
            for entry in retryable {
                ui.push_id(&entry.txid, |ui| {
                    ui.add_space(GAP_SM);
                    ui.label(format!("{} · fee {}", Amount(entry.amount), Amount(entry.fee)));
                    ui.label(RichText::new(&entry.txid).monospace().size(11.0));
                    if !entry.memo.is_empty() { ui.label(&entry.memo); }
                    if app.retry_payment.as_deref() == Some(entry.txid.as_str()) {
                        ui.label("Broadcast this exact saved payment to its original recipient?");
                        ui.horizontal_wrapped(|ui| {
                            if primary_button(ui, "Confirm one retry", app.wallet_sync_error.is_none() && app.node.is_some()).clicked() {
                                app.retry_withheld(&entry.txid, ui.ctx());
                            }
                            if ghost_button(ui, "Cancel").clicked() { app.retry_payment = None; }
                        });
                    } else if ghost_button(ui, "Review retry").clicked() {
                        app.retry_payment = Some(entry.txid.clone());
                    }
                });
            }
        });
    }

    let stuck: Vec<_> = entries
        .iter()
        .filter(|e| {
            e.direction == Direction::Sent
                && e.is_pending()
                && !e.quarantined
                && now_for_stuck.saturating_sub(e.timestamp) > STUCK_AFTER_SECS
        })
        .collect();
    if let Some(oldest) = stuck.iter().min_by_key(|e| e.timestamp) {
        let n = stuck.len();
        egui::Frame::none()
            .fill(glass_alert(WARN))
            .stroke(Stroke::NONE)
            .rounding(Rounding::same(ROUND))
            .inner_margin(egui::Margin::symmetric(14.0, 12.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    dot(ui, WARN, true);
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(if n == 1 {
                            "One payment is still awaiting confirmation".to_string()
                        } else {
                            format!("{n} payments are still awaiting confirmation")
                        })
                        .size(13.0)
                        .strong(),
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Sent {} and not yet confirmed in this wallet's scanned chain. \
                         Check synchronization and the recipient before taking action. \
                         The original payment may still confirm; sending a replacement \
                         can pay twice. Its inputs remain reserved.",
                        ago(oldest.timestamp, now_for_stuck)
                    ))
                    .size(11.5)
                    .color(TEXT_DIM),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ghost_button(ui, "Check network status").clicked() {
                        app.view = View::Network;
                    }
                    ui.label(
                        RichText::new("Rescan does not cancel a payment.")
                            .size(11.0)
                            .color(TEXT_DIM),
                    );
                });
            });
        ui.add_space(12.0);
    }

    let needle = app.activity_filter.to_lowercase();
    let filtered: Vec<_> = entries
        .iter()
        .filter(|e| {
            needle.is_empty()
                || e.memo.to_lowercase().contains(&needle)
                || e.direction.label().to_lowercase().contains(&needle)
                || e.txid.contains(&needle)
        })
        .collect();

    card(ui, |ui| {
        ui.set_width(ui.available_width());
        if filtered.is_empty() {
            empty_state(
                ui,
                if entries.is_empty() {
                    "No transactions yet"
                } else {
                    "Nothing matches that filter"
                },
                if entries.is_empty() {
                    "Share your address or start mining. Incoming payments and rewards appear here."
                } else {
                    "Try a shorter memo, a transaction ID or another direction."
                },
            );
            ui.horizontal(|ui| {
                if entries.is_empty() {
                    if primary_button(ui, "Receive NIGHT", true).clicked() {
                        app.view = View::Receive;
                    }
                } else if ghost_button(ui, "Clear filter").clicked() {
                    app.activity_filter.clear();
                }
            });
        } else {
            let now = now_unix();
            // Measured once, outside the loop. Inside it, `available_width`
            // shrinks after the first row and again when the scroll bar shows,
            // so every row got a different budget and the columns drifted.
            const RECEIPT_W: f32 = 88.0;
            let row_w = ui.available_width();
            // A list, not a stack of cards. The default spacing put ten points
            // between every row on top of each row's own margins, which is
            // what made five payments fill a window.
            ui.spacing_mut().item_spacing.y = 4.0;
            for e in filtered {
                let can_receipt = matches!(e.direction, Direction::Received | Direction::Mined);
                let body_w = (row_w - if can_receipt { RECEIPT_W } else { 0.0 }).max(240.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(body_w, 0.0),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| {
                            ui.set_width(body_w);
                            activity_row(ui, e, now);
                        },
                    );
                    if can_receipt && ghost_button(ui, "Receipt").clicked() {
                        match app
                            .wallet
                            .lock()
                            .ok()
                            .and_then(|w| w.receipt_json(&e.txid).ok())
                        {
                            Some(json) => {
                                ui.ctx().copy_text(json.clone());
                                // Put it through the same check the recipient
                                // will run, and show the same card. Handing
                                // over a disclosure without seeing what it
                                // discloses is how people reveal more than
                                // they meant to.
                                app.proof_input = json;
                                check_receipt(app);
                                // …and take the owner to it. The card is below
                                // the whole history list, so on a wallet with
                                // any history at all "see the card below" was
                                // an instruction to go looking.
                                app.proof_scroll = true;
                                app.toasts
                                    .success(ui.ctx(), "Receipt copied — opening its Proof Card");
                            }
                            None => app.toasts.error(ui.ctx(), "Could not build a receipt"),
                        }
                    }
                });
            }
        }
    });

    if app.proof_scroll {
        select_workspace(ui.ctx(), "activity", 1);
        ui.ctx().request_repaint();
    }
}

fn proof_workspace(app: &mut App, ui: &mut egui::Ui) {
    titled_card(ui, "Check a receipt", |ui| {
        ui.set_width(ui.available_width());
        if std::mem::take(&mut app.proof_scroll) {
            ui.scroll_to_cursor(Some(egui::Align::Min));
        }
        ui.label(
            RichText::new(
                "Check a receipt — one you were given, or one you are about to give. A \
                 receipt discloses a single payment without handing over the view key \
                 that would show every other one.",
            )
            .size(12.0)
            .color(TEXT_DIM),
        );
        ui.add_space(10.0);
        field_label(ui, "Receipt", None);
        let changed = ui
            .add(
                egui::TextEdit::multiline(&mut app.proof_input)
                    .margin(FIELD_MARGIN)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("Paste the receipt JSON"),
            )
            .changed();
        // Re-check as it is typed, and — the part that matters — throw the old
        // answer away the moment the text changes. A verdict left standing
        // beside a different receipt is a verdict about the wrong document.
        if changed {
            check_receipt(app);
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ghost_button(ui, "Check").clicked() {
                check_receipt(app);
            }
            if ghost_button(ui, "Clear").clicked() {
                app.proof_input.clear();
                app.proof_result = None;
            }
        });
        match &app.proof_result {
            None => {}
            Some(Err(problem)) => {
                ui.add_space(10.0);
                ui.colored_label(DANGER, problem);
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Nothing about this document has been established. Do not treat \
                         it as evidence of anything.",
                    )
                    .size(12.0)
                    .color(TEXT_DIM),
                );
            }
            Some(Ok(proof)) => {
                ui.add_space(12.0);
                divider(ui);
                ui.add_space(10.0);
                proof_card(ui, proof);
            }
        }
    });
}

// ---------------------------------------------------------------- mining ---

pub fn mining(app: &mut App, ui: &mut egui::Ui) {
    let mining = app.is_mining();
    let (difficulty, blocks_found, hashes_total, blocks) = app
        .status
        .as_ref()
        .map(|s| (s.difficulty, s.blocks_found, s.hashes_total, s.blocks))
        .unwrap_or((0, 0, 0, 0));

    card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let mut enabled = app.reward_sound;
            if crate::widgets::check(ui, &mut enabled, "Mining reward sound") {
                app.set_reward_sound(enabled);
            }
        });
        if let Some(error) = &app.reward_sound_error {
            ui.label(RichText::new(error).size(11.5).color(TEXT_DIM));
        }
        ui.add_space(4.0);
        // One big switch, lit while it runs. No fee either way: the whole
        // block reward goes to this wallet.
        ui.vertical_centered(|ui| {
            if crate::fx::power_button(ui, mining, 150.0, app.hashrate.current, app.block_found_at)
                .on_hover_text(if mining {
                    "Stop mining"
                } else {
                    "Start mining"
                })
                .clicked()
            {
                app.set_mining(!mining);
            }
            ui.label(
                RichText::new(if mining { "Mining" } else { "Start mining" })
                    .size(20.0)
                    .strong(),
            );
            ui.label(
                RichText::new(if mining {
                    let engine = if app.gpu_mining {
                        "GPU".to_string()
                    } else {
                        format!("{} CPU threads", app.mining_threads)
                    };
                    format!(
                        "{} · {engine} · no fee",
                        format_hashrate(app.hashrate.current)
                    )
                } else {
                    "Press the button · no fee, the whole reward is yours".to_string()
                })
                .size(13.0)
                .color(if mining { ACCENT_HI } else { TEXT_DIM }),
            );
        });
        ui.add_space(14.0);
        crate::fx::chain_strip(ui, blocks, mining);

        if mining {
            if let Some(status) = &app.status {
                if !status.mining_idle.is_empty() {
                    ui.label(
                        RichText::new(format!("Waiting: {}", status.mining_idle)).color(TEXT_DIM),
                    );
                }
            }
        }
        ui.add_space(16.0);
        let lifetime = lifetime_mined(app);
        metric_grid(
            ui,
            &[
                (
                    "HASHRATE",
                    format_hashrate(app.hashrate.current),
                    if mining { ACCENT_HI } else { TEXT_DIM },
                ),
                ("THIS SESSION", format_int(blocks_found), SUCCESS),
                ("LIFETIME MINED", night_compact(lifetime), TEXT),
                ("TOTAL HASHES", format_int(hashes_total), TEXT),
            ],
            false,
        );

        if app.hashrate.history.len() > 2 && app.hashrate.history.iter().any(|v| *v > 0.0) {
            ui.add_space(16.0);
            crate::fx::area_chart(ui, &app.hashrate.history, 96.0);
        }

        ui.add_space(16.0);
        let max_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(8)
            .clamp(1, 64) as i32;
        ui.label(RichText::new("CPU threads").size(12.0).color(TEXT_DIM));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let room = (ui.available_width() - 150.0).clamp(160.0, 420.0);
            if let Some(n) = crate::fx::slider_int(
                ui,
                "mining-threads",
                app.mining_threads as i32,
                1,
                max_threads,
                room,
            ) {
                app.set_mining_threads(n as usize);
            }
            ui.label(
                RichText::new(format!("{} × 32 MiB RAM", app.mining_threads))
                    .size(11.0)
                    .color(TEXT_DIM),
            );
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Each thread holds its own Argon2 workspace. Leave one core for the wallet. Change lands on the next template — no restart.",
            )
            .size(11.0)
            .color(TEXT_DIM),
        );

        if nightfall_node::runtime::GPU_AVAILABLE {
            ui.add_space(14.0);
            ui.label(RichText::new("GPU").size(12.0).color(TEXT_DIM));
            ui.add_space(4.0);
            let mut on = app.gpu_mining;
            if check(
                ui,
                &mut on,
                if cfg!(target_os = "macos") {
                    "Mine with the Apple GPU (Metal) instead of CPU threads"
                } else {
                    "Mine with the NVIDIA GPU (CUDA) instead of CPU threads"
                },
            ) {
                app.set_gpu_mining(on);
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Experimental. Uses about 4 GiB of GPU memory while on and replaces the \
                     CPU threads above. The GPU must pass a self-test against the CPU hash \
                     first, every GPU hit is recomputed on the CPU before a block is sent, \
                     and on any mismatch or driver error the GPU switches itself off.",
                )
                .size(11.0)
                .color(TEXT_DIM),
            );
        }
    });

    ui.add_space(14.0);

    paired_cards(
        ui,
        "row-2623",
        320.0,
        |ui| {
            titled_card(ui, "Difficulty", |ui| {
                ui.label(
                    RichText::new(format_int(difficulty))
                        .size(22.0)
                        .monospace()
                        .strong(),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Retargeted every block using a linearly-weighted moving average over \
                     the last 90 blocks, aiming at 15 second intervals.",
                    )
                    .size(11.5)
                    .color(TEXT_DIM),
                );
                ui.add_space(10.0);
                let expected = if app.hashrate.current > 0.0 {
                    let secs = difficulty as f64 / app.hashrate.current.max(1.0);
                    if secs < 90_000.0 {
                        format!("≈ one block every {}", human_duration(secs))
                    } else {
                        "Block time beyond a day at this hashrate".to_string()
                    }
                } else {
                    "Start mining to estimate your block time".to_string()
                };
                ui.label(RichText::new(expected).size(12.0).color(ACCENT_HI));
            });
        },
        |ui| {
            titled_card(ui, "Rewards", |ui| {
                let maturity = app.maturity();
                let tip = app.tip_height();
                let balances = app
                    .wallet
                    .lock()
                    .map(|w| w.balances(tip, maturity))
                    .unwrap_or_default();

                kv(
                    ui,
                    "Block subsidy",
                    RichText::new(format!("{} NIGHT", night(reward_at(blocks)))).monospace(),
                );
                kv(
                    ui,
                    "Immature",
                    RichText::new(night(balances.immature))
                        .monospace()
                        .color(WARN),
                );
                kv(
                    ui,
                    "Maturity",
                    RichText::new(format!("{maturity} blocks")).monospace(),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Mining pays only the block subsidy. Transaction fees are burned, so \
                     nobody profits from congestion.",
                    )
                    .size(11.5)
                    .color(TEXT_DIM),
                );
            });
        },
    );

    // --- rewards still ripening ---
    let ripening: Vec<(u64, u64)> = app
        .wallet
        .lock()
        .map(|w| {
            let mut v: Vec<(u64, u64)> = w
                .outputs()
                .iter()
                .filter(|o| !o.spent)
                .filter_map(|o| {
                    w.blocks_until_mature(o, app.tip_height(), app.maturity())
                        .map(|left| (o.value, left))
                })
                .collect();
            v.sort_by_key(|(_, left)| *left);
            v.truncate(8);
            v
        })
        .unwrap_or_default();

    if !ripening.is_empty() {
        ui.add_space(14.0);
        titled_card(ui, "Rewards unlocking soon", |ui| {
            ui.set_width(ui.available_width());
            for (value, blocks_left) in ripening {
                let progress_pct =
                    1.0 - (blocks_left as f32 / app.maturity().max(1) as f32).clamp(0.0, 1.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(night(value))
                            .monospace()
                            .size(12.5)
                            .color(TEXT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{} blocks left", format_int(blocks_left)))
                                .size(11.5)
                                .color(WARN),
                        );
                    });
                });
                ui.add_space(3.0);
                progress(ui, progress_pct, "");
                ui.add_space(9.0);
            }
        });
    }
}

fn next_unlock(app: &App) -> Option<(u64, u64)> {
    let tip = app.tip_height();
    let maturity = app.maturity();
    app.wallet.lock().ok().and_then(|w| {
        let mut soonest: Option<(u64, u64)> = None;
        for o in w.outputs().iter().filter(|o| !o.spent) {
            if let Some(left) = w.blocks_until_mature(o, tip, maturity) {
                match soonest {
                    Some((_, best)) if left >= best => {}
                    _ => soonest = Some((o.value, left)),
                }
            }
        }
        soonest
    })
}

fn lifetime_mined(app: &App) -> u64 {
    app.wallet
        .lock()
        .ok()
        .map(|w| {
            w.history()
                .iter()
                .filter(|e| e.direction == Direction::Mined && e.height.is_some())
                .map(|e| e.amount)
                .sum()
        })
        .unwrap_or(0)
}

fn format_peer_versions(map: &std::collections::BTreeMap<String, usize>) -> String {
    if map.is_empty() {
        return "No handshake versions yet".into();
    }
    let mut merged: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (agent, n) in map {
        let label = agent.rsplit('/').next().unwrap_or(agent).to_string();
        *merged.entry(label).or_insert(0) += *n;
    }
    merged
        .into_iter()
        .map(|(v, n)| format!("{n}× {v}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn reward_at(height: u64) -> u64 {
    let halvings = height / nightfall_types::HALVING_INTERVAL_BLOCKS;
    if halvings >= 64 {
        return 0;
    }
    (nightfall_types::INITIAL_BLOCK_REWARD_NIGHT * DARKS_PER_NIGHT) >> halvings
}

fn peers_zero_reason(app: &App, peers: usize, blocks: u64) -> Option<String> {
    if peers > 0 {
        return None;
    }
    if app.network == NetworkId::Devnet {
        return Some("Local Devnet: zero peers is expected. Start mining to create Devnet test coins; this app does not sync Mainnet and test coins have no value.".into());
    }
    let s = app.status.as_ref()?;
    if s.loading {
        return Some(format!(
            "P2P is closed until the chain file is loaded. Last tip on disk: block {}.",
            format_int(s.blocks)
        ));
    }
    let port = app.network.default_p2p_port();
    let mut msg = String::new();
    if let Some(err) = &s.last_dial_error {
        msg.push_str(&format!("Last dial failed: {err}. "));
    }
    if blocks <= 1 {
        msg.push_str(&format!(
            "This node is still at genesis. Allow outbound TCP {port} \
             through your firewall. Other listeners are available from nightfallcoin.org/peers."
        ));
    } else {
        msg.push_str(&format!(
            "No live socket. Outbound to a seed on port {port} is enough — \
             you do not have to be reachable. If this stays at zero, {port} is \
             blocked or the compiled seed is full; Core asks \
             https://nightfallcoin.org/peers for other listeners."
        ));
    }
    Some(msg)
}

fn human_duration(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.0} s")
    } else if secs < 3600.0 {
        format!("{:.1} min", secs / 60.0)
    } else {
        format!("{:.1} h", secs / 3600.0)
    }
}

// --------------------------------------------------------------- network ---

pub fn network(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    let status = app.status.clone();
    let s = status.as_ref();

    card(ui, |ui| {
        ui.set_width(ui.available_width());
        let peers = s.map(|s| s.live_peers).unwrap_or(0);
        let blocks = s.map(|s| s.blocks).unwrap_or(0);
        let tor_on = s.map(|st| st.tor_proxy).unwrap_or(false);
        ui.horizontal(|ui| {
            dot(ui, if peers > 0 { SUCCESS } else { WARN }, false);
            ui.add_space(6.0);
            ui.label(
                RichText::new(if peers > 0 {
                    format!(
                        "Connected to {peers} peer{}",
                        if peers == 1 { "" } else { "s" }
                    )
                } else if s.map(|s| s.loading).unwrap_or(false) {
                    "No peers — chain still loading".to_string()
                } else if crate::app::IS_DEV_BUILD {
                    "Local Devnet — isolated test node".to_string()
                } else {
                    "No peers — disconnected".to_string()
                })
                .size(20.0)
                .strong(),
            );
        });
        ui.add_space(4.0);
        // How many, never where: the lights are placed by their number, not by
        // any address, so the picture leaks nothing a screenshot could share.
        crate::fx::globe(ui, 380.0, peers, s.map(|s| s.reachable_nodes).unwrap_or(0));
        ui.add_space(10.0);
        metric_grid(
            ui,
            &[
                (
                    "PEERS",
                    peers.to_string(),
                    if peers > 0 { SUCCESS } else { WARN },
                ),
                ("TIP", format_int(blocks), TEXT),
                (
                    "TOR",
                    if tor_on { "on".into() } else { "off".into() },
                    if tor_on { SUCCESS } else { TEXT_FAINT },
                ),
                (
                    "LISTEN",
                    if crate::app::IS_DEV_BUILD {
                        "Loopback · auto".into()
                    } else {
                        app.network.default_p2p_port().to_string()
                    },
                    TEXT_DIM,
                ),
            ],
            false,
        );
        if let Some(reason) = peers_zero_reason(app, peers, s.map(|s| s.blocks).unwrap_or(0)) {
            ui.add_space(8.0);
            ui.label(RichText::new(reason).size(12.0).color(TEXT_DIM));
        }
        ui.add_space(10.0);
        ui.label(RichText::new("Add a peer").size(12.0).color(TEXT_DIM));
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut app.peer_input)
                    .margin(FIELD_MARGIN)
                    .desired_width(280.0)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("host:port"),
            );
            let submit = ui.add_enabled(
                !app.peer_input.trim().is_empty(),
                egui::Button::new("Connect")
                    .fill(glass_inner())
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(ROUND_PILL))
                    .min_size(Vec2::new(0.0, 34.0)),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if submit.clicked() || enter {
                if let Some(node) = &app.node {
                    match node.add_peer(&app.peer_input) {
                        Ok(()) => {
                            app.toasts
                                .success(ctx, format!("Peer added: {}", app.peer_input.trim()));
                            app.peer_input.clear();
                        }
                        Err(e) => app.toasts.error(ctx, e.to_string()),
                    }
                }
            }
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(if crate::app::IS_DEV_BUILD {
                "This preview listens only on loopback ports assigned by the operating system. No public listener or port forwarding is needed. It does not join mainnet.".to_owned()
            } else { format!(
                "Live sockets: {peers}. Others reach you on port {}. Forward it to \
                 accept incoming connections. Outbound to a seed is enough to \
                 stay on the tip — you do not have to be dialable. Transactions \
                 leave this node as a Dandelion stem (one random hop), not a \
                 broadcast.",
                app.network.default_p2p_port()
            ) })
            .size(11.0)
            .color(TEXT_DIM),
        );

        let known = app.node.as_ref().map(|n| n.peers()).unwrap_or_default();
        if !known.is_empty() {
            ui.add_space(14.0);
            ui.label(RichText::new("Known peers").size(12.0).color(TEXT_DIM));
            ui.add_space(6.0);
            for p in known.iter().take(12) {
                ui.horizontal(|ui| {
                    dot(ui, SUCCESS, false);
                    ui.add_space(4.0);
                    ui.label(RichText::new(p).monospace().size(12.0).color(TEXT));
                });
            }
        }

        ui.add_space(14.0);
        ui.label(RichText::new("Peer versions").size(12.0).color(TEXT_DIM));
        ui.add_space(4.0);
        let empty_versions = std::collections::BTreeMap::new();
        ui.label(
            RichText::new(format_peer_versions(
                s.map(|st| &st.peer_versions).unwrap_or(&empty_versions),
            ))
            .size(12.0)
            .color(if peers > 0 { TEXT } else { TEXT_FAINT }),
        );
        ui.label(
            RichText::new(
                "Self-reported in the handshake — not verified. Only the wire version is enforced.",
            )
            .size(10.5)
            .color(TEXT_DIM),
        );
    });

    ui.add_space(14.0);

    let tor_on = app.status.as_ref().map(|st| st.tor_proxy).unwrap_or(false);
    titled_card(ui, "Network privacy", |ui| {
        ui.set_width(ui.available_width());
        if crate::app::IS_DEV_BUILD && app.network == NetworkId::Devnet {
            kv(
                ui,
                "Mode",
                RichText::new("Local test network").color(ACCENT_HI),
            );
            ui.label(RichText::new(
                "This Devnet preview starts without Tor, public seed discovery or inherited proxy settings. \
                 Its listener uses loopback. No public-network privacy claim is made for this local test."
            ).size(12.0).color(TEXT_DIM));
            return;
        }
        ui.label(
            RichText::new(
                "Outbound connections can go through Tor. Your ISP then sees only \
                 a SOCKS handshake, not which seed you dial. Destination hostnames \
                 are not resolved locally.",
            )
            .size(12.0)
            .color(TEXT_DIM),
        );
        ui.add_space(10.0);
        kv(
            ui,
            "SOCKS5 / Tor",
            RichText::new(if tor_on { "on" } else { "off" })
                .monospace()
                .color(if tor_on { SUCCESS } else { TEXT_FAINT }),
        );
        kv(
            ui,
            "Tx relay",
            RichText::new("Dandelion stem / fluff").monospace(),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut app.proxy_input)
                    .margin(FIELD_MARGIN)
                    .desired_width(280.0)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("127.0.0.1:9050"),
            );
            if ghost_button(ui, "Apply").clicked() {
                match app.apply_proxy() {
                    Ok(()) => app.toasts.success(
                        ctx,
                        if matches!(app.proxy_input.trim(), "" | "off" | "none" | "clearnet") {
                            "Tor off — new dials go clearnet"
                        } else {
                            "SOCKS5 saved — new outbound dials try Tor first"
                        },
                    ),
                    Err(e) => app.toasts.error(ctx, e.to_string()),
                }
            }
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Tor is the default (127.0.0.1:9050). If Tor is down, dials \
                 fall back to clearnet and this meter goes off. Type off to \
                 disable. .onion seeds never fall back.",
            )
            .size(11.0)
            .color(TEXT_DIM),
        );
    });

    ui.add_space(GAP_LG);

    paired_cards(
        ui,
        "row-3101",
        320.0,
        |ui| {
            titled_card(ui, "Chain", |ui| {
                kv(
                    ui,
                    "Network",
                    RichText::new(app.network.as_str()).monospace(),
                );
                kv(
                    ui,
                    "Protocol version",
                    RichText::new(nightfall_types::PROTOCOL_VERSION.to_string()).monospace(),
                );
                kv(
                    ui,
                    "Wallet version",
                    RichText::new(crate::app::WALLET_VERSION).monospace(),
                );
                kv(
                    ui,
                    "Blocks",
                    RichText::new(format_int(s.map(|s| s.blocks).unwrap_or(0))).monospace(),
                );
                kv(
                    ui,
                    "Tip",
                    RichText::new(short_hex(&s.map(|s| s.tip.clone()).unwrap_or_default()))
                        .monospace(),
                );
                let tip_full = s.map(|st| st.tip.clone()).unwrap_or_default();
                if !tip_full.is_empty() && copyable(ui, &tip_full, true) {
                    app.toasts.success(ctx, "Tip hash copied");
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let busy = app
                        .chain_check_busy
                        .load(std::sync::atomic::Ordering::SeqCst);
                    if ui
                        .add_enabled_ui(!crate::app::IS_DEV_BUILD, |ui| {
                            ghost_button(
                                ui,
                                if busy {
                                    "  Checking…  "
                                } else {
                                    "  Same chain as the seed?  "
                                },
                            )
                        })
                        .inner
                        .on_hover_text(if crate::app::IS_DEV_BUILD {
                            "An isolated Devnet has no public mainnet tip to compare against."
                        } else {
                            "Ask the public seed to compare chain tips."
                        })
                        .clicked()
                        && !busy
                    {
                        app.start_chain_check();
                    }
                });
                ui.add_space(4.0);
                ui.label(
            RichText::new(
                "Asks nightfallcoin.org/network.json. The site sees that you checked — not a private probe.",
            )
            .size(10.5)
            .color(TEXT_DIM),
        );
                if let Some(check) = &app.chain_check {
                    ui.add_space(8.0);
                    if let Some(err) = &check.error {
                        ui.label(RichText::new(err).size(12.0).color(DANGER));
                    } else {
                        use crate::app::ChainMatch;
                        let (text, colour) = match check.verdict {
                            ChainMatch::Same { ahead: 0 } => (
                                format!(
                                    "Same chain as the public seed, height {}.",
                                    format_int(check.public_height)
                                ),
                                SUCCESS,
                            ),
                            ChainMatch::Same { ahead } => (
                                format!(
                                    "Same chain as the public seed. Yours is {} block(s) further; \
                                     the seed's answer is a little older.",
                                    format_int(ahead)
                                ),
                                SUCCESS,
                            ),
                            ChainMatch::Behind { by } => (
                                format!(
                                    "The public seed is {} block(s) ahead at height {}. That is \
                                     normal for a moment. Check again once this node has caught up.",
                                    format_int(by),
                                    format_int(check.public_height)
                                ),
                                TEXT_DIM,
                            ),
                            ChainMatch::Different => (
                                format!(
                                    "Different block at height {}. Yours: tip {} at {}. Seed: {}. \
                                     Two blocks found at once look like this for a minute; if it \
                                     stays, the chains have split.",
                                    format_int(check.public_height),
                                    short_hex(&check.our_tip),
                                    format_int(check.our_height),
                                    short_hex(&check.public_tip)
                                ),
                                WARN,
                            ),
                        };
                        ui.label(RichText::new(text).size(12.0).color(colour));
                        ui.label(
                            RichText::new(format!("Genesis {}", short_hex(&check.genesis)))
                                .size(11.0)
                                .color(TEXT_DIM),
                        );
                    }
                }
                kv(
                    ui,
                    "Total work",
                    RichText::new(format_int(
                        s.map(|s| s.total_work).unwrap_or(0).min(u64::MAX as u128) as u64,
                    ))
                    .monospace(),
                );
                kv(
                    ui,
                    "P2P port",
                    RichText::new(if crate::app::IS_DEV_BUILD {
                        "Loopback · automatic".into()
                    } else {
                        app.network.default_p2p_port().to_string()
                    })
                    .monospace(),
                );
                kv(
                    ui,
                    "Mempool",
                    RichText::new(s.map(|s| s.mempool).unwrap_or(0).to_string()).monospace(),
                );
            });
        },
        |ui| {
            titled_card(ui, "Ledger state", |ui| {
                kv(
                    ui,
                    "UTXOs",
                    RichText::new(format_int(s.map(|s| s.utxos).unwrap_or(0) as u64)).monospace(),
                );
                kv(
                    ui,
                    "Kernels",
                    RichText::new(
                        s.filter(|s| s.counts_verified)
                            .map(|s| format_int(s.kernels))
                            .unwrap_or_else(|| "unknown".into()),
                    )
                    .monospace(),
                );
                kv(
                    ui,
                    "UTXO root",
                    RichText::new(short_hex(
                        &s.map(|s| s.utxo_root.clone()).unwrap_or_default(),
                    ))
                    .monospace(),
                );
                let ok = s.map(|s| s.supply_ok).unwrap_or(false);
                kv(
                    ui,
                    "Supply invariant",
                    RichText::new(if ok { "verified" } else { "FAILED" }).color(status_color(ok)),
                );
            });
        },
    );
}

// -------------------------------------------------------------- settings ---

/// Settings → Vault → Auto-lock. Returns a newly chosen mode.
pub fn auto_lock_card(
    ui: &mut egui::Ui,
    current: crate::vault_ui::AutoLock,
) -> Option<crate::vault_ui::AutoLock> {
    use crate::vault_ui::AutoLock;
    titled_card(ui, "Auto-lock", |ui| {
        ui.set_width(ui.available_width());
        let labels: Vec<&str> = AutoLock::ALL.iter().map(|mode| mode.label()).collect();
        let selected = AutoLock::ALL
            .iter()
            .position(|mode| *mode == current)
            .unwrap_or(0);
        let picked = segmented(ui, "auto-lock", &labels, selected).map(|i| AutoLock::ALL[i]);
        let shown = picked.unwrap_or(current);
        ui.add_space(8.0);
        let text = match shown {
            AutoLock::Leave => {
                "Locks as soon as you switch to another app or minimise the window, and \
                 after 5 minutes without input. The safest choice."
            }
            AutoLock::Idle5 | AutoLock::Idle15 | AutoLock::Idle60 => {
                "Stays unlocked while you work in other windows and locks after this long \
                 without input in the wallet."
            }
            AutoLock::Never => {
                "Stays unlocked until you lock it yourself (⌘L, or Ctrl+L) or quit Core. \
                 Anyone who can use this computer while Core is open can send your coins."
            }
        };
        ui.label(RichText::new(text).size(11.5).color(TEXT_DIM));
        if shown != AutoLock::Leave {
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Your password still protects the wallet file on disk. Lock wallet and \
                     quitting Core always lock it.",
                )
                .size(11.0)
                .color(TEXT_FAINT),
            );
        }
        picked.filter(|mode| *mode != current)
    })
}

pub fn settings(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    // Width comes from the page shell — banners and these cards share it.
    let section = workspace_switch(
        ui,
        "settings",
        &["Vault", "Recovery", "Contacts", "Node", "About"],
    );
    if section != 1 {
        app.recovery_studio.clear();
        app.reveal_mnemonic = false;
        app.reveal_seed = false;
        app.reveal_view_key = false;
    }
    if section == 0 {
        app.show_vault_settings(ui, ctx);
        return;
    }
    app.vault_ui.clear_fields();
    if section == 1 {
        let address = app.wallet.lock().ok().and_then(|wallet| wallet.address());
        app.recovery_studio.show(ui, address.as_ref());
        ui.add_space(14.0);
        titled_card(ui, "Recovery words", |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(
                    "The 24 words are the wallet — the same phrase the phone and browser use. \
                 Anyone who reads them owns the coins. Write them on paper. Never a screenshot, \
                 chat or cloud note. These words are not a Bitcoin seed.",
                )
                .size(12.0)
                .color(TEXT_DIM),
            );
            ui.add_space(12.0);

            let (storage_path, encrypted) = app
                .wallet
                .lock()
                .map(|w| {
                    if w.is_vault() {
                        (
                            w.seed_path
                                .with_file_name("core.seed.vault")
                                .join("wallet.nfv")
                                .display()
                                .to_string(),
                            true,
                        )
                    } else {
                        (w.seed_path.display().to_string(), false)
                    }
                })
                .unwrap_or_default();
            field_label(ui, "Wallet storage", None);
            if copyable(ui, &storage_path, true) {
                app.toasts.success(ctx, "Path copied");
            }
            kv(
                ui,
                "Protection",
                RichText::new(if encrypted {
                    "Encrypted Vault"
                } else {
                    "Legacy seed — not encrypted"
                })
                .color(if encrypted { SUCCESS } else { WARN }),
            );

            ui.add_space(12.0);
            if app.reveal_mnemonic {
                let phrase = app
                    .wallet
                    .lock()
                    .map(|w| w.recovery_phrase())
                    .unwrap_or_default();
                if copyable(ui, &phrase, true) {
                    app.toasts.info(ctx, "Phrase copied — handle with care");
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ghost_button(ui, "Hide words").clicked() {
                        app.reveal_mnemonic = false;
                    }
                    if !app.backup_acked && ghost_button(ui, "I wrote these words down").clicked() {
                        app.ack_backup();
                        app.toasts.success(ctx, "Backup acknowledged");
                    }
                });
            } else if ghost_button(ui, "Reveal 24 words").clicked() {
                app.reveal_mnemonic = true;
            }

            ui.add_space(10.0);
            if app.reveal_seed {
                let seed = app.wallet.lock().map(|w| w.seed_hex()).unwrap_or_default();
                ui.label(
                    RichText::new("Hex seed (same 32 bytes as the words)")
                        .size(11.0)
                        .color(TEXT_DIM),
                );
                ui.add_space(4.0);
                if copyable(ui, &seed, true) {
                    app.toasts.info(ctx, "Hex seed copied — handle with care");
                }
                ui.add_space(6.0);
                if ghost_button(ui, "Hide hex").clicked() {
                    app.reveal_seed = false;
                }
            } else if ghost_button(ui, "Show hex seed").clicked() {
                app.reveal_seed = true;
            }
        });

        ui.add_space(14.0);

        titled_card(ui, "View key", |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(
                    "A view key lets someone see every amount and memo you send or receive — an \
                 accountant or auditor, for example. It cannot spend anything. To prove a \
                 single payment instead, copy a Receipt from the Activity list.",
                )
                .size(12.0)
                .color(TEXT_DIM),
            );
            ui.add_space(12.0);
            if app.reveal_view_key {
                let vk = app
                    .wallet
                    .lock()
                    .map(|w| w.view_key_string())
                    .unwrap_or_default();
                if copyable(ui, &vk, true) {
                    app.toasts.success(ctx, "View key copied");
                }
                ui.add_space(6.0);
                if ghost_button(ui, "Hide view key").clicked() {
                    app.reveal_view_key = false;
                }
            } else if ghost_button(ui, "Show view key").clicked() {
                app.reveal_view_key = true;
            }
        });
    }

    if section == 3 {
        titled_card(ui, "Chain & scan", |ui| {
            ui.set_width(ui.available_width());
            let (scanned, outputs) = app
                .wallet
                .lock()
                .map(|w| (w.scanned_to(), w.outputs().len()))
                .unwrap_or((0, 0));
            kv(
                ui,
                "Scanned to block",
                RichText::new(format_int(scanned)).monospace(),
            );
            kv(
                ui,
                "Known outputs",
                RichText::new(outputs.to_string()).monospace(),
            );
            // A path is not a value that fits on a row, and a truncated one is
            // no use to anybody. It wraps, and it can be copied.
            ui.add_space(GAP_MD);
            field_label(ui, "Data folder", None);
            if copyable(ui, &app.datadir.display().to_string(), true) {
                app.toasts.success(ui.ctx(), "Path copied");
            }

            ui.add_space(12.0);
            let pruned = app.status.as_ref().map(|s| s.pruned).unwrap_or(false);
            let prune_height = app.status.as_ref().map(|s| s.prune_height).unwrap_or(0);
            if pruned {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "This node is pruned. Bodies start at height {}. \
                     Rescan from genesis needs an archive node or the phone/web light API.",
                        format_int(prune_height)
                    ))
                    .size(11.5)
                    .color(WARN),
                );
            }
            ui.add_space(12.0);
            if ui
                .add_enabled(
                    !pruned && !app.syncing.load(std::sync::atomic::Ordering::SeqCst),
                    egui::Button::new("Rescan from genesis"),
                )
                .clicked()
            {
                app.startup_complete = false;
                app.last_sync_at = None;
                if let Some(node) = app.node.clone() {
                    let wallet = std::sync::Arc::clone(&app.wallet);
                    let signal = std::sync::Arc::clone(&app.sync_signal);
                    let syncing = std::sync::Arc::clone(&app.syncing);
                    let access = std::sync::Arc::clone(&app.wallet_scan_access);
                    let paused = std::sync::Arc::clone(&app.wallet_paused);
                    syncing.store(true, std::sync::atomic::Ordering::SeqCst);
                    std::thread::spawn(move || {
                        let Ok(_access) = access.lock() else {
                            syncing.store(false, std::sync::atomic::Ordering::SeqCst);
                            return;
                        };
                        let result = wallet
                            .lock()
                            .map_err(|_| "wallet busy".to_string())
                            .and_then(|mut w| {
                                if paused.load(std::sync::atomic::Ordering::SeqCst) || !w.can_scan()
                                {
                                    return Err("Rescan cancelled: wallet is being secured.".into());
                                }
                                w.rescan(&node).map_err(|e| e.to_string())
                            });
                        syncing.store(false, std::sync::atomic::Ordering::SeqCst);
                        if let Ok(mut slot) = signal.lock() {
                            *slot = Some(result);
                        }
                    });
                    app.toasts.info(ctx, "Rescanning from genesis…");
                }
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new("Re-reads the chain and replaces local history; notes/receipts may be lost. Export a backup first. Blocked while payments or reservations are pending.")
                    .size(10.5)
                    .color(TEXT_DIM),
            );

            ui.add_space(16.0);
            ui.label(
                RichText::new(
                    "Resync the chain file if BLOCKS is frozen on a dead branch. \
                 Wallet keys stay. Coinbase mined on the abandoned tip does not come back.",
                )
                .size(12.0)
                .color(TEXT_DIM),
            );
            ui.add_space(8.0);
            if app.resync_confirm {
                ui.label(
                RichText::new(
                    "This backs up the chain file and downloads it again. Wallet keys stay. This can take minutes to hours.",
                )
                .size(11.5)
                .color(WARN),
            );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if primary_button(ui, "  Resync now  ", true).clicked() {
                        app.resync_chain(ctx);
                    }
                    if ghost_button(ui, "Cancel").clicked() {
                        app.resync_confirm = false;
                    }
                });
            } else if ghost_button(ui, "Resync chain, keep wallet").clicked() {
                app.resync_confirm = true;
            }
        });
    }

    if section == 2 {
        titled_card(ui, "Address book", |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Local labels for nf1 addresses you send to. Never published.")
                    .size(12.0)
                    .color(TEXT_DIM),
            );
            ui.add_space(10.0);
            // Name, address and Add used to be 140 + 280 + a button, added up
            // by hand. On a narrow window that row was 21 points wider than the
            // card, and an overflowing card pushes out the page it sits in —
            // which is why every card *below* Contacts was also the wrong
            // width. The row is measured now, and stacks when it has to.
            let gap = ui.spacing().item_spacing.x;
            let add_w = ghost_button_width(ui, "Add");
            // A TextEdit's `desired_width` is its *inner* width; the margin is
            // added outside it.
            let field_pad = FIELD_MARGIN.sum().x;
            let room = ui.available_width();
            let shared = room - add_w - gap * 2.0 - field_pad * 2.0;
            let name_w = (shared * 0.32).min(140.0);
            let addr_w = shared - name_w;
            // Below this the address field shows a dozen characters of a
            // 70-character address, which tells nobody anything.
            let add_clicked = if addr_w >= 200.0 {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut app.book_name)
                            .margin(FIELD_MARGIN)
                            .desired_width(name_w)
                            .hint_text("Name"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut app.book_addr)
                            .margin(FIELD_MARGIN)
                            .desired_width(addr_w)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("nf1…"),
                    );
                    ghost_button(ui, "Add").clicked()
                })
                .inner
            } else {
                let full = (room - field_pad).max(80.0);
                ui.add(
                    egui::TextEdit::singleline(&mut app.book_name)
                        .margin(FIELD_MARGIN)
                        .desired_width(full)
                        .hint_text("Name"),
                );
                ui.add_space(GAP_SM);
                ui.add(
                    egui::TextEdit::singleline(&mut app.book_addr)
                        .margin(FIELD_MARGIN)
                        .desired_width(full)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("nf1…"),
                );
                ui.add_space(GAP_SM);
                ghost_button(ui, "Add").clicked()
            };
            if add_clicked {
                match app
                    .address_book
                    .add(app.book_name.clone(), app.book_addr.clone())
                {
                    Ok(()) => {
                        let _ = app.address_book.save(&app.datadir);
                        app.book_name.clear();
                        app.book_addr.clear();
                        app.toasts.success(ctx, "Contact saved");
                    }
                    Err(e) => app.toasts.error(ctx, e),
                }
            }
            ui.add_space(8.0);
            let entries = app.address_book.entries.clone();
            let remove_w = ghost_button_width(ui, "Remove");
            for e in entries {
                ui.horizontal(|ui| {
                    // A contact name is typed by the owner, so the row cannot
                    // be sized from it: one long name would widen this card,
                    // and a card wider than the page widens every card under
                    // it. Each part gets a column, and the name truncates.
                    let room = ui.available_width();
                    let hex_w = (room * 0.3).min(110.0);
                    let name_w = (room - remove_w - hex_w - gap * 2.0).max(60.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(name_w, 0.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_width(name_w);
                            ui.add(egui::Label::new(RichText::new(&e.name).size(12.5)).truncate());
                        },
                    );
                    ui.allocate_ui_with_layout(
                        Vec2::new(hex_w, 0.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_width(hex_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(short_hex(&e.address))
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_DIM),
                                )
                                .truncate(),
                            );
                        },
                    );
                    if ghost_button(ui, "Remove").clicked() {
                        app.address_book.remove(&e.address);
                        let _ = app.address_book.save(&app.datadir);
                    }
                });
            }
        });
    }

    if section == 3 {
        ui.add_space(GAP_LG);
        titled_card(ui, "Storage", |ui| {
            ui.set_width(ui.available_width());
            let mut prune = app.prune;
            if check(
                ui,
                &mut prune,
                "Prune old blocks — keep UTXO + last 500 bodies",
            ) {
                app.set_prune(prune, ctx);
            }
            ui.add_space(4.0);
            ui.label(
            RichText::new(
                "Laptop default for a chain that no longer fits in RAM. Seeds stay full archives. \
                 After prune you cannot rescan stealth outputs from genesis on this machine — \
                 use the phone/web wallet (light API) or Resync chain from a seed.",
            )
            .size(11.0)
            .color(TEXT_DIM),
        );
            if let Some(s) = &app.status {
                if s.pruned {
                    ui.add_space(6.0);
                    kv(
                        ui,
                        "Bodies from",
                        RichText::new(format_int(s.prune_height)).monospace(),
                    );
                }
            }
        });

        ui.add_space(GAP_LG);
        titled_card(ui, "Reachability", |ui| {
            ui.set_width(ui.available_width());
            let mut upnp = app.upnp;
            if check(
                ui,
                &mut upnp,
                "Open the P2P port on my router automatically (UPnP)",
            ) {
                app.set_upnp(upnp, ctx);
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Off by default. When on, the wallet asks your router to forward the P2P \
                     port to this computer, so other nodes can connect to you and the network \
                     depends less on a few seeds. Your router then accepts connections for \
                     NIGHTFALLCOIN, and your IP address can be passed on to other nodes as a \
                     place to connect. Not used when a proxy (Tor) is set. Takes effect at the \
                     next start.",
                )
                .size(11.0)
                .color(TEXT_DIM),
            );
            if let Some(status) = app.status.as_ref().and_then(|s| s.upnp.clone()) {
                ui.add_space(6.0);
                kv(ui, "Router", RichText::new(status).size(12.0));
            }
            if let Some(s) = &app.status {
                ui.add_space(4.0);
                kv(
                    ui,
                    "Reachable nodes known",
                    RichText::new(format_int(s.reachable_nodes as u64)).monospace(),
                );
            }
        });

        ui.add_space(14.0);

        titled_card(ui, "Window", |ui| {
            ui.set_width(ui.available_width());
            let mut tray = app.close_to_tray;
            if check(
                ui,
                &mut tray,
                "Closing minimises instead of quitting — mining keeps running",
            ) {
                app.set_close_to_tray(tray);
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "The window goes to the Dock, or to the taskbar on Windows, and clicking \
                     it there brings the wallet back. The menu-bar item does the same. Turn \
                     this off and closing the window ends the wallet and stops mining.",
                )
                .size(11.0)
                .color(TEXT_DIM),
            );
            ui.add_space(14.0);
            let mut still = app.reduce_motion;
            if check(ui, &mut still, "Reduce motion") {
                app.set_reduce_motion(still);
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Turns off page transitions, springs, rolling numbers and celebrations. \
                     Everything still works the same. ⌘K opens a quick search for pages and \
                     common actions; ⌘1 to ⌘7 jump straight to a page.",
                )
                .size(11.0)
                .color(TEXT_DIM),
            );
        });
    }

    if section == 4 {
        titled_card(ui, "About", |ui| {
            ui.set_width(ui.available_width());
            kv(
                ui,
                "Wallet version",
                RichText::new(crate::app::WALLET_VERSION).monospace(),
            );
            kv(
                ui,
                "Network",
                RichText::new(app.network.as_str()).monospace(),
            );
            kv(
                ui,
                "Max supply",
                RichText::new(format!("{} NIGHT", format_int(MAX_SUPPLY_NIGHT))).monospace(),
            );
            kv(ui, "Premine", RichText::new("0").monospace().color(SUCCESS));
            kv(
                ui,
                "Fee model",
                RichText::new("100% burned").monospace().color(WARN),
            );
            kv(
                ui,
                "Amount privacy",
                RichText::new("Pedersen + Bulletproofs").color(SUCCESS),
            );
            kv(
                ui,
                "Recipient privacy",
                RichText::new("one-time keys, unlinkable").color(SUCCESS),
            );
            kv(
                ui,
                "Graph privacy",
                RichText::new("obscured by aggregation, not erased").color(WARN),
            );
            kv(
                ui,
                "Proof of work",
                RichText::new("Nighthash-v2 · Argon2id 32 MiB").color(SUCCESS),
            );

            ui.add_space(12.0);
            inset_note(ui, WARN, |ui| {
                ui.label(
                    RichText::new("Not independently audited.")
                        .size(12.0)
                        .color(WARN)
                        .strong(),
                );
                ui.add_space(3.0);
                ui.label(
                    RichText::new(
                        "Amounts and addresses are hidden. The transaction graph is still \
                         linkable. Do not treat NIGHT as money you can afford to lose.",
                    )
                    .size(11.0)
                    .color(TEXT_DIM),
                );
            });
        });

        ui.add_space(20.0);
    }
    let _ = Amount::ZERO;
}

// ----------------------------------------------------------- onboarding ---

pub fn onboarding(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context) {
    // The mark and the network now live in `screen_header`, which the caller
    // draws. A second copy of them here was the same fact stated twice, one
    // line apart, in two different sizes.
    app.show_onboarding(ui, ctx);
}

#[cfg(test)]
mod amount_field_tests {
    use super::amount_field_text;
    use crate::app::parse_amount;

    #[test]
    fn max_fills_in_an_amount_the_field_accepts() {
        for darks in [1, 100_000_000, 274_799_900_000, 8_999_999_912_345_678] {
            let text = amount_field_text(darks);
            assert!(!text.contains(','), "{text}");
            assert_eq!(parse_amount(&text), Ok(darks), "{text}");
        }
    }
}

#[cfg(test)]
mod auto_lock_card_tests {
    use super::*;
    use crate::vault_ui::AutoLock;

    #[test]
    fn auto_lock_card_fits_narrow_and_wide_settings() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        // Core's window is at least 1160 points wide, so Settings content is
        // never narrower than about 560.
        for width in [560.0, 760.0, 1100.0] {
            for mode in AutoLock::ALL {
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
                        assert_eq!(auto_lock_card(ui, mode), None, "no click, no change");
                        assert!(
                            ui.min_rect().right() <= right + 1.0,
                            "{mode:?} overflows at {width}"
                        );
                    });
                });
            }
        }
    }
}
