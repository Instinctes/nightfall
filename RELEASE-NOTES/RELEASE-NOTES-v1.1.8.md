# NIGHTFALLCOIN 1.1.8 — sealed storage for pruned nodes

1.1.8 makes the chain files of pruned nodes tamper-evident and lays the
groundwork for starting a new wallet from a verified checkpoint. Consensus
rules, supply, emission, block reward, block time, proof of work and the
wallet file are unchanged, and nodes on 1.1.1 to 1.1.7 stay fully compatible.

## Pruned nodes: sealed, and migrated in place

A pruned node keeps only recent block bodies, plus the UTXO set and the block
headers. Until now those two files were trusted on their size and on having
been written by the same installation. From 1.1.8 the node also records a
fingerprint of both ("seals") every time it saves, and checks them on every
start. A pruned datadir whose files no longer match their seals is refused
instead of loaded.

**Updating needs nothing from you.** On the first start, a pruned datadir
written by 1.1.x is sealed in place:

- only when it was written by this same installation and every file still has
  the size that was recorded for it;
- the chain files themselves are not rewritten — only the two seals are added
  to `chain-meta.json`;
- on our own pruned relay (about 625,000 blocks) this took 4 seconds.

A pruned datadir that does not qualify — copied from another machine, or with
files that changed size — is refused with clear instructions instead:

- **nightfalld / Node Kit:** stop the node, then run
  `nightfall-nodekit upgrade-pruned --datadir PATH --force`. The old chain
  files are moved into a recovery backup, the wallet is kept, and the node
  resyncs.
- **Core:** the window offers *Recover legacy pruned chain (keep wallet)*,
  which does the same after a confirmation.

Saving a block on a pruned node takes a little longer because of the seals
(measured on a mainnet-sized chain: 450 ms → 650 ms per block). Nodes that keep
the whole chain, which is the default in Core, are not affected.

## Checkpoint snapshots

New commands export and import the chain state at the newest checkpoint built
into the release (block 540,000), anchored to that checkpoint:

- `nightfalld export-checkpoint-snapshot --out FILE`
- `nightfalld import-checkpoint-snapshot --from FILE` (into a fresh datadir;
  disabled with `NIGHTFALL_NO_ASSUME_VALID`)

The importer rechecks every header up to the checkpoint, every unspent output
against its block, the UTXO root, the kernel sum and the supply. On mainnet
data an import took 13 seconds instead of a full replay; blocks after the
checkpoint are then validated normally.

Core can use such a snapshot for **Fast start** of a brand-new wallet. This
stays switched off until a snapshot is published next to the chain archive;
until then Fast start uses the full archive exactly as in 1.1.7. A wallet with
any history never uses a snapshot.

On a node started from a snapshot, the historical kernel and transaction
counts before the checkpoint are not known. Core, `nightfalld` and the RPC
`status` now say so (`null`) instead of showing a misleading zero.

## Tests

- Interrupted writes and a full disk while saving refuse cleanly and leave the
  previous state intact.
- A node killed abruptly recovers exactly the same chain and supply on its
  own, without peers.

## Thank you, nightfall-wizard

Most of this release was written by
[nightfall-wizard](https://github.com/nightfall-wizard): the storage seals, the
in-place migration, the checkpoint snapshots and their importer, the Core
recovery path, and the write-failure and crash-recovery tests — several
thousand lines, revised again and again through review and measured against
real mainnet data. The same contributor also brought the bounded coin
selection, the IPv6 peer filter, the fail-closed mobile scan and the Android
GPU fix in 1.1.7, and the real multi-node devnet fault harness that checks
partitions, competing chains and recovery before every release. A big thank
you for all of it.

## Upgrading

Close Core completely before replacing the app or binary. Keep your 24 words
and an encrypted wallet backup, and never delete your data folder to update.

## Build and verification

Official macOS arm64/Intel, Windows x64 and Linux x64 release artifacts are
built by GitHub Actions with `--locked`, gated by platform tests, and published
with SHA256 manifests and GitHub build provenance. Verify with
`scripts/check_release_provenance.py` or `gh attestation verify <file> --repo
Instinctes/nightfall`. Provenance is not Apple notarisation, Windows
Authenticode signing or an independent security audit.
