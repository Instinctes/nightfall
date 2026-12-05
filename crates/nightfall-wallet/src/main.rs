//! NIGHTFALLCOIN CLI wallet. Talks to a local `nightfalld` over RPC.

use clap::{Parser, Subcommand, ValueEnum};
use nightfall_consensus::Block;
use nightfall_crypto::Address;
use nightfall_storage::default_data_dir;
use nightfall_types::{Amount, NetworkId, COIN_NAME, DARKS_PER_NIGHT, TICKER};
use nightfall_wallet::Wallet;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

/// Default fee: 0.001 NIGHT.
const DEFAULT_FEE_DARKS: u64 = DARKS_PER_NIGHT / 1_000;

#[derive(Parser, Debug)]
#[command(name = "nightfall-wallet", about = "NIGHTFALLCOIN wallet", version)]
struct Cli {
    #[arg(long, global = true)]
    datadir: Option<PathBuf>,

    #[arg(long, value_enum, global = true, default_value_t = Net::Devnet)]
    network: Net,

    #[arg(long, global = true, default_value = "wallet.seed")]
    seed_file: String,

    /// nightfalld RPC host:port (default 127.0.0.1:<network rpc port>)
    #[arg(long, global = true)]
    rpc: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    About,
    /// Create the wallet if it does not exist and print the address.
    Init,
    /// Print the receive address.
    Address,
    /// Print the watch-only view key. Reveals amounts and memos; cannot spend.
    ExportViewKey,
    /// Pull blocks from the node and find outputs belonging to this wallet.
    Sync,
    /// Stay connected to the node and scan every new block as it lands.
    Follow,
    /// Discard local scan state and re-scan from genesis.
    Rescan,
    Balance,
    /// List owned outputs.
    Outputs,
    Send {
        /// Recipient address (nf1…).
        #[arg(long)]
        to: String,
        /// Amount in whole NIGHT unless --darks is given.
        #[arg(long)]
        amount: u64,
        #[arg(long, default_value_t = false)]
        darks: bool,
        #[arg(long, default_value_t = DEFAULT_FEE_DARKS)]
        fee_darks: u64,
        #[arg(long, default_value = "")]
        memo: String,
    },
    NodeStatus,
    /// Ask the node to re-prove the global supply invariant.
    VerifySupply,
    /// Prove one received output without sharing the view key.
    ProveOutput {
        /// Output commitment hex (txid of a receive/mine history line).
        #[arg(long)]
        commit: String,
    },
    /// Export a signed receipt for a history entry (txid prefix ok).
    ExportReceipt {
        #[arg(long)]
        txid: String,
    },
    /// Verify a receipt JSON file.
    VerifyReceipt {
        #[arg(long)]
        file: PathBuf,
    },
    /// Checkout prototype (devnet/testnet only): write an invoice and print
    /// the payment request that settles it.
    Invoice {
        /// Your reference. A payment settles the invoice only by quoting it.
        #[arg(long)]
        reference: String,
        /// Amount in darks. Omit to let the payer choose.
        #[arg(long)]
        darks: Option<u64>,
        #[arg(long, default_value = "")]
        description: String,
        /// Your own deadline, seconds from now. Late payments still count.
        #[arg(long)]
        expires_in: Option<u64>,
    },
    /// Checkout prototype (devnet/testnet only): sync, then show every
    /// invoice with its current confirmation-policy status.
    Till {
        /// Confirmation threshold; reaching it does not remove reorg risk.
        #[arg(long, default_value_t = nightfall_wallet::counter::DEFAULT_CONFIRMATIONS)]
        confirmations: u64,
        /// Print JSON lines instead of text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Net {
    Mainnet,
    Testnet,
    Devnet,
}

impl From<Net> for NetworkId {
    fn from(n: Net) -> Self {
        match n {
            Net::Mainnet => NetworkId::Mainnet,
            Net::Testnet => NetworkId::Testnet,
            Net::Devnet => NetworkId::Devnet,
        }
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let network: NetworkId = cli.network.into();
    let datadir = cli.datadir.unwrap_or_else(|| default_data_dir(network));
    let rpc = cli
        .rpc
        .unwrap_or_else(|| format!("127.0.0.1:{}", network.default_rpc_port()));

    match cli.command {
        Commands::About => {
            println!("{COIN_NAME} ({TICKER}) wallet");
            println!("Protocol v{}", nightfall_types::PROTOCOL_VERSION);
            println!("Shielded by default · 100% fee burn · RPC {rpc}");
            return Ok(());
        }
        Commands::NodeStatus => {
            let res = rpc_call(&rpc, "status", json!({}))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            return Ok(());
        }
        Commands::VerifySupply => {
            let res = rpc_call(&rpc, "verify_supply", json!({}))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            return Ok(());
        }
        Commands::VerifyReceipt { file } => {
            let raw = std::fs::read_to_string(&file)?;
            let receipt: nightfall_wallet::PaymentReceipt = serde_json::from_str(&raw)?;
            // Print the report, never the raw fields. The fields are what the
            // document claims; the report is what was checked, and on an older
            // receipt those are not the same set.
            let proof = nightfall_wallet::verify_receipt(&receipt)?;
            println!("signature ok");
            println!("kind........... {}", proof.kind.as_str());
            println!("address........ {}", proof.address);
            println!("amount......... {}", Amount(proof.amount_darks));
            println!("height......... {}", proof.height);
            if !proof.memo.is_empty() {
                println!("memo........... {}", proof.memo);
            }
            println!("version........ {}", proof.version);
            println!();
            println!("what this proves");
            println!("  {}", proof.summary());
            println!();
            println!("what it does not");
            for line in proof.not_established() {
                println!("  - {line}");
            }
            return Ok(());
        }
        _ => {}
    }

    if matches!(
        cli.command,
        Commands::Invoice { .. } | Commands::Till { .. }
    ) && network == NetworkId::Mainnet
    {
        anyhow::bail!(
            "the checkout commands are a devnet/testnet prototype and are not enabled on mainnet"
        );
    }

    let mut wallet = Wallet::open(&datadir, network, &cli.seed_file)?;

    match cli.command {
        Commands::Init => {
            println!("wallet......... {}", wallet.seed_path.display());
            println!("network........ {network}");
            println!("address........ {}", wallet.address_string());
            println!();
            println!("Back up the seed file. Losing it loses the coins permanently.");
        }

        Commands::Address => println!("{}", wallet.address_string()),

        Commands::ExportViewKey => {
            println!("{}", wallet.view_key_string());
            eprintln!();
            eprintln!("This key reveals every amount and memo you send or receive.");
            eprintln!("It cannot spend. Share it only with someone you want to have that view.");
        }

        Commands::ProveOutput { commit } => {
            let r = wallet.prove_output(&commit)?;
            println!("{}", r.to_json()?);
        }

        Commands::ExportReceipt { txid } => {
            let r = wallet.prove_history(&txid)?;
            println!("{}", r.to_json()?);
        }

        Commands::Rescan => {
            wallet.reset_scan()?;
            let n = sync(&mut wallet, &rpc, 0)?;
            println!("rescanned from genesis, found {n} output(s)");
            println!("balance........ {}", wallet.balance());
        }

        Commands::Sync => {
            // Always from the birth height, not from `scanned_to`. An
            // incremental tail cannot see a reorg that replaced earlier
            // blocks, and that is how a confirmed payment vanished: the
            // wallet never looked at the part of the chain that changed.
            let from = wallet.birth_height();
            let n = sync(&mut wallet, &rpc, from)?;
            println!("scanned to height {}", wallet.scanned_to());
            println!("new outputs.... {n}");
            println!("balance........ {}", wallet.balance());
        }

        Commands::Follow => {
            follow(&mut wallet, &rpc)?;
        }

        Commands::Balance => {
            println!("{}", wallet.balance());
            println!("outputs........ {}", wallet.spendable_count());
        }

        Commands::Outputs => {
            for o in wallet.outputs() {
                println!(
                    "{} {:>18}  height={:<8} {}{}",
                    if o.spent { "spent " } else { "unspent" },
                    Amount(o.value).to_string(),
                    o.height,
                    &o.commit.to_hex()[..16],
                    if o.memo.is_empty() {
                        String::new()
                    } else {
                        format!("  memo: {}", o.memo)
                    }
                );
            }
        }

        Commands::Send {
            to,
            amount,
            darks,
            fee_darks,
            memo,
        } => {
            let to_addr = Address::decode(&to)
                .map_err(|e| anyhow::anyhow!("recipient address rejected: {e}"))?;
            let amount_darks = if darks {
                amount
            } else {
                amount
                    .checked_mul(DARKS_PER_NIGHT)
                    .ok_or_else(|| anyhow::anyhow!("amount overflow"))?
            };

            let tx = wallet.create_payment(&to_addr, amount_darks, fee_darks, &memo)?;
            let txid = tx.txid().to_hex();
            // Record first, then send: a lost answer must not leave a sent
            // payment unknown to the wallet (audit R08). A refusal releases
            // the coins again; no answer keeps the payment pending, and the
            // next sync offers it to the node again.
            wallet.mark_pending_spend(&tx)?;
            let res = match rpc_call(&rpc, "submit_tx", json!({ "tx": tx })) {
                Ok(res) => res,
                Err(e) if e.to_string().starts_with("node error:") => {
                    let spent: std::collections::BTreeSet<[u8; 32]> =
                        tx.inputs.iter().map(|i| i.commit.0).collect();
                    wallet.release_sends(std::slice::from_ref(&txid), &spent)?;
                    return Err(e.context("the node refused the payment; nothing was sent"));
                }
                Err(e) => {
                    return Err(e.context(
                        "no answer from the node; the payment stays pending and is offered again on the next sync",
                    ))
                }
            };
            anyhow::ensure!(
                res.get("txid").and_then(|v| v.as_str()) == Some(txid.as_str()),
                "the node answered for a different transaction; the payment stays pending"
            );

            println!("sent........... {}", Amount(amount_darks));
            println!("fee (burned)... {}", Amount(fee_darks));
            println!("txid........... {}", tx.txid().to_hex());
            println!("node........... {}", serde_json::to_string(&res)?);
            println!();
            println!("The transaction is in the mempool until a block is mined.");
        }

        Commands::Invoice {
            reference,
            darks,
            description,
            expires_in,
        } => {
            let now = now_unix();
            let invoice = nightfall_wallet::counter::Invoice {
                reference,
                amount_darks: darks,
                description,
                created_unix: now,
                expires_unix: expires_in.map(|s| now.saturating_add(s)),
                closed_note: None,
            };
            wallet.add_invoice(invoice.clone())?;
            let address = Address::decode(&wallet.address_string())
                .map_err(|e| anyhow::anyhow!("own address: {e}"))?;
            let request = nightfall_wallet::counter::request_for(&invoice, address, network);
            println!("{}", request.to_uri());
            eprintln!();
            eprintln!("A request is not a payment. Run `till` to see whether it was paid");
            eprintln!(
                "and whether the payment meets your confirmation policy (reorg risk remains)."
            );
        }

        Commands::Till {
            confirmations,
            json,
        } => {
            let from = wallet.birth_height();
            sync(&mut wallet, &rpc, from)?;
            let st = rpc_call(&rpc, "status", json!({}))?;
            let tip = st
                .get("tip_height")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("node did not report its tip height"))?;
            for (invoice, status) in wallet.till(now_unix()) {
                let settled = nightfall_wallet::counter::settlement(&status, tip, confirmations);
                let state = match settled {
                    nightfall_wallet::counter::Settlement::NotPaid => "not_paid".to_owned(),
                    nightfall_wallet::counter::Settlement::Unconfirmed => "unconfirmed".to_owned(),
                    nightfall_wallet::counter::Settlement::Confirming { have, need } => {
                        format!("confirming:{have}/{need}")
                    }
                    nightfall_wallet::counter::Settlement::Confirmed => "confirmed".to_owned(),
                    nightfall_wallet::counter::Settlement::ClosedByHand => "closed".to_owned(),
                };
                if json {
                    println!(
                        "{}",
                        json!({
                            "reference": invoice.reference,
                            "asked_darks": invoice.amount_darks,
                            "received_darks": status.received_darks,
                            "invoice": status.headline(),
                            "settlement": state,
                            "tip_height": tip,
                            "candidates": status.candidates.len(),
                        })
                    );
                } else {
                    println!(
                        "{:<16} {:<28} {}",
                        invoice.reference,
                        status.headline(),
                        settled.headline()
                    );
                }
            }
        }

        Commands::About
        | Commands::NodeStatus
        | Commands::VerifySupply
        | Commands::VerifyReceipt { .. } => unreachable!(),
    }

    Ok(())
}

/// Validate one nonempty RPC page before advancing the CLI wallet scan.
///
/// get_blocks returns an inclusive, contiguous range from the requested height.
/// A malformed page must never be folded into wallet history. In particular,
/// u64::MAX has no successor and must not wrap the next RPC request to zero.
fn next_scan_page_height(
    start: u64,
    heights: impl IntoIterator<Item = u64>,
) -> anyhow::Result<u64> {
    let mut next = start;
    let mut count = 0usize;
    for actual in heights {
        if count == 128 {
            anyhow::bail!("node returned more than 128 blocks in one RPC page");
        }
        if actual != next {
            anyhow::bail!("non-contiguous RPC block page: expected height {next}, got {actual}");
        }
        next = next
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("RPC block height overflow"))?;
        count += 1;
    }
    if count == 0 {
        anyhow::bail!("empty RPC block page cannot advance scan");
    }
    Ok(next)
}

/// Pull blocks from the node in batches and scan them as one chain.
///
/// Scanning each page on its own made reconcile treat the first page as the
/// whole history: every output past page one was dropped, and a sync that
/// stopped there lost them for good.
fn sync(wallet: &mut Wallet, rpc: &str, from: u64) -> anyhow::Result<u32> {
    let st = rpc_call(rpc, "status", json!({}))?;
    if st.get("pruned").and_then(|v| v.as_bool()).unwrap_or(false) {
        let avail = st.get("prune_height").and_then(|v| v.as_u64()).unwrap_or(0);
        if from < avail {
            anyhow::bail!(
                "node is pruned; bodies start at height {avail}. Cannot scan from {from}. \
                 Point the wallet at an archive node (a seed) or the light API"
            );
        }
    }
    let mut height = from;
    let mut all = Vec::new();

    loop {
        let res = rpc_call(rpc, "get_blocks", json!({ "from": height, "limit": 128 }))?;
        let blocks: Vec<Block> = serde_json::from_value(res)?;
        if blocks.is_empty() {
            break;
        }
        // Reject malformed, repeated, out-of-order, or overflowing RPC pages
        // before they can reach the wallet's reconciliation step.
        let next = next_scan_page_height(height, blocks.iter().map(|b| b.header.height.0))?;
        all.extend(blocks);
        height = next;
    }
    if all.is_empty() {
        return Ok(0);
    }
    wallet.scan_blocks(&all)
}

/// Open `scan_subscribe` and rescan whenever the tip moves.
fn follow(wallet: &mut Wallet, rpc: &str) -> anyhow::Result<()> {
    let n = sync(wallet, rpc, wallet.birth_height())?;
    println!(
        "initial scan... {n} new output(s), height {}",
        wallet.scanned_to()
    );
    println!("balance........ {}", wallet.balance());
    println!("following tip — Ctrl+C to stop");

    let stream = TcpStream::connect(rpc)
        .map_err(|e| anyhow::anyhow!("cannot reach nightfalld at {rpc}: {e}"))?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    let req = with_rpc_auth(json!({
        "method": "scan_subscribe",
        "params": { "from": wallet.scanned_to(), "limit": 256 },
        "id": 1
    }));
    writeln!(writer, "{req}")?;
    writer.flush()?;

    while let Some(line) = read_rpc_line(&mut reader)? {
        let res: serde_json::Value = serde_json::from_str(line.trim())
            .map_err(|e| anyhow::anyhow!("bad response from node: {e}"))?;
        if let Some(e) = res.get("error").and_then(|v| v.as_str()) {
            anyhow::bail!("node error: {e}");
        }
        let Some(page) = res.get("result") else {
            continue;
        };
        if page
            .get("heartbeat")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let tip = page.get("tip_height").and_then(|v| v.as_u64()).unwrap_or(0);
        let from = wallet
            .scanned_to()
            .saturating_sub(64)
            .max(wallet.birth_height());
        let n = sync(wallet, rpc, from)?;
        if n > 0 {
            println!("height {tip}  +{n} output(s)  balance {}", wallet.balance());
        }
    }
    Ok(())
}

/// One reply from the node may be this long. Scan pages are bounded by the
/// node far below it; a broken or hostile node configured here can no longer
/// make the wallet buffer an endless line (audit R13).
const MAX_RPC_LINE_BYTES: u64 = 16 * 1024 * 1024;

/// Read one newline-terminated reply, refusing anything longer than
/// [`MAX_RPC_LINE_BYTES`]. `None` at a clean end of stream.
fn read_rpc_line<R: BufRead>(reader: &mut R) -> anyhow::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = std::io::Read::take(reader, MAX_RPC_LINE_BYTES + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    anyhow::ensure!(
        n as u64 <= MAX_RPC_LINE_BYTES,
        "node reply exceeds {MAX_RPC_LINE_BYTES} bytes"
    );
    Ok(Some(
        String::from_utf8(buf).map_err(|_| anyhow::anyhow!("node reply is not UTF-8"))?,
    ))
}

/// Attach `NF_RPC_TOKEN`, when set, the way the node expects it.
fn with_rpc_auth(mut req: serde_json::Value) -> serde_json::Value {
    if let Ok(token) = std::env::var("NF_RPC_TOKEN") {
        if !token.is_empty() {
            req["auth"] = serde_json::Value::String(token);
        }
    }
    req
}

fn rpc_call(
    addr: &str,
    method: &str,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let stream = TcpStream::connect(addr)
        .map_err(|e| anyhow::anyhow!("cannot reach nightfalld at {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;

    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    let req = with_rpc_auth(json!({ "method": method, "params": params, "id": 1 }));
    writeln!(writer, "{req}")?;
    writer.flush()?;

    let line = read_rpc_line(&mut reader)?
        .ok_or_else(|| anyhow::anyhow!("node closed the connection without answering"))?;

    let res: serde_json::Value = serde_json::from_str(line.trim())
        .map_err(|e| anyhow::anyhow!("bad response from node: {e}"))?;

    if let Some(e) = res.get("error").and_then(|v| v.as_str()) {
        anyhow::bail!("node error: {e}");
    }
    Ok(res.get("result").cloned().unwrap_or(json!(null)))
}

#[cfg(test)]
mod rpc_scan_page_tests {
    use super::next_scan_page_height;

    #[test]
    fn accepts_one_block_and_consecutive_pages() {
        assert_eq!(next_scan_page_height(0, [0]).unwrap(), 1);
        assert_eq!(next_scan_page_height(10, [10, 11, 12]).unwrap(), 13);
        assert_eq!(next_scan_page_height(0, 0..128).unwrap(), 128);
        assert_eq!(next_scan_page_height(128, 128..130).unwrap(), 130);
    }

    #[test]
    fn rejects_gaps_duplicates_reordering_and_wrong_starts() {
        for page in [
            vec![11],
            vec![10, 10],
            vec![10, 12],
            vec![10, 9],
            vec![9, 10],
        ] {
            assert!(
                next_scan_page_height(10, page.clone()).is_err(),
                "accepted malformed page: {page:?}"
            );
        }
    }

    #[test]
    fn rejects_empty_and_oversized_pages() {
        assert!(next_scan_page_height(10, []).is_err());
        assert!(next_scan_page_height(0, 0..129).is_err());
    }

    #[test]
    fn does_not_wrap_rpc_height_at_u64_max() {
        assert_eq!(
            next_scan_page_height(u64::MAX - 1, [u64::MAX - 1]).unwrap(),
            u64::MAX
        );
        assert!(next_scan_page_height(u64::MAX, [u64::MAX]).is_err());
        assert!(next_scan_page_height(u64::MAX - 1, [u64::MAX - 1, u64::MAX]).is_err());
    }
}

#[cfg(test)]
mod rpc_scan_integration_tests;
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
