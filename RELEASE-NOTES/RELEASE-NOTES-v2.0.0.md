# NIGHTFALLCOIN 2.0.0 — network upgrade at block 720,000

**Every node, miner and pool must update before block 720,000.** 2.0.0
schedules a network upgrade (a hard fork) at block 720,000. Up to that block
nothing changes and 2.0.0 runs side by side with 1.1.x. From block 720,000 on,
nodes that have not updated follow their own chain and no longer see the
network's blocks or payments.

Supply, emission, block reward, block time, proof of work, addresses, the
wallet file and the data folder are unchanged. Your coins and your 24 words
stay exactly as they are.

## What changes at block 720,000

**Block size is a rule, not only a habit**
- A block may hold at most 1,024 inputs, 600 outputs and 256 kernels.
- 1.1.9 already made miners build blocks that fit one network message. From
  the upgrade, every node also refuses a block that does not, so a block that
  cannot be relayed can no longer split the network.

**Bounded output data**
- The encrypted data attached to an output may be at most 256 bytes. Wallets
  use 120 bytes, so nothing changes for payments.

**The coinbase flag is part of the UTXO root**
- The UTXO root in every block header now also commits to whether an output
  came from a block reward. Nodes can no longer disagree about which outputs
  are still maturing while agreeing on the root.
- An unspent output that already exists is never overwritten, on any path.

**Minimum fee for relaying**
- Nodes relay and accept into their mempool only transactions that pay at
  least 0.001 NIGHT, and at least 0.0001 NIGHT per output.
- Every wallet already pays 0.001 NIGHT for a normal payment, so nothing
  changes for you. Floods of free transactions stop being free.

## What changes right away

**A more compact network format**
- Two 2.0.0 nodes agree during the handshake to send binary data as hex text
  instead of lists of numbers. Blocks get roughly a third smaller on the wire,
  and syncing gets faster.
- 1.1.x nodes are still spoken to in the old format, so the network stays in
  one piece until the upgrade height.

## Timeline

- At the current pace of about 15 seconds per block, block 720,000 is
  expected around **20 December 2026**. The countdown on nightfallcoin.org
  shows the current estimate.
- Update well before then. A node or miner still on 1.1.x at block 720,000
  stops following the network; its mined blocks are refused, and payments it
  shows after that height are not on the network's chain.

## Upgrading

Close Core completely before replacing the app or binary. Node operators:
replace `nightfalld` and restart the service. Pools and miners: update the
node you mine against. Keep your 24 words and an encrypted wallet backup, and
never delete your data folder to update.

## Thank you

The upgrade closes the remaining findings from the security review by
**Thunder** (goodgamer10710 on Discord) that 1.1.9 could not fix without a
change to the consensus rules. Thank you again.

## Build and verification

Official macOS arm64/Intel, Windows x64 and Linux x64 release artifacts are
built by GitHub Actions with `--locked`, gated by platform tests, and published
with SHA256 manifests and GitHub build provenance. Verify with
`scripts/check_release_provenance.py` or `gh attestation verify <file> --repo
Instinctes/nightfall`. Provenance is not Apple notarisation, Windows
Authenticode signing or an independent security audit.
