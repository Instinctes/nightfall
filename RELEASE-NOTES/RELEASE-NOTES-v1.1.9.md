# NIGHTFALLCOIN 1.1.9 — security release

**Please update every node, miner and wallet.** 1.1.9 closes several ways in
which a peer or a sender could stop a node, stop blocks from confirming
payments, or cut a miner off from the network. None of them could create
coins, spend someone else's coins or reveal amounts or addresses.

Consensus rules, supply, emission, block reward, block time, proof of work, the
wallet file and the data folder are unchanged, and nodes on 1.1.1 to 1.1.8 stay
compatible. A full advisory with the details will follow once the network has
had time to update.

## What changed

**Block building**
- Miners now choose only the transactions that fit one block together, by
  inputs, outputs, kernels and size on the wire.
- What does not fit waits for the next block instead of blocking every
  template.
- A block is never larger than one network message can carry.

**Transaction checks**
- Range proofs and signatures from peers, the RPC and the phone API are checked
  without holding the node's main lock.
- A transaction that was already checked is not checked again.
- Each peer has a budget for how much verification it can ask for.

**Blocks from peers**
- Proof of work of a pushed block is hashed without the main lock.
- A peer that keeps sending blocks with invalid work is disconnected.
- Competing branches are only looked for within the reorg window.

**Serving data**
- `get_blocks` replies and the phone API's `scan_feed` pages are bounded by
  size, not only by block count, and are built without holding the lock for
  long.

**Connections**
- One address may hold at most four inbound connections.

**Mempool**
- The mempool is also capped by size.
- A full mempool now answers with an error instead of reporting a payment as
  accepted that was never stored or relayed.

**Wallet files**
- Seed files are created private (owner-only) from the first byte on Linux and
  macOS, and so is a new wallet folder.

**Air transfers and payment requests**
- Air transfers carry a 16-byte digest instead of 6 bytes. Transfers from
  older wallets are still read.
- Payment requests refuse escaped characters that never need escaping, so one
  request has one spelling.

## Thank you

A big thank you to **Thunder** (goodgamer10710 on Discord), a NIGHT miner who
reviewed the 1.1.7 source line by line, found and reported these issues
responsibly, and gave us the time to fix them before anything was made public.
The network is safer because of that work.

## Upgrading

Close Core completely before replacing the app or binary. Node operators:
replace `nightfalld` and restart the service. Keep your 24 words and an
encrypted wallet backup, and never delete your data folder to update.

## Build and verification

Official macOS arm64/Intel, Windows x64 and Linux x64 release artifacts are
built by GitHub Actions with `--locked`, gated by platform tests, and published
with SHA256 manifests and GitHub build provenance. Verify with
`scripts/check_release_provenance.py` or `gh attestation verify <file> --repo
Instinctes/nightfall`. Provenance is not Apple notarisation, Windows
Authenticode signing or an independent security audit.
