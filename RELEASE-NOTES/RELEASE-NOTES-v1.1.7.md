# NIGHTFALLCOIN 1.1.7 — choose when the wallet locks

1.1.7 lets you choose when Core locks your wallet. Consensus rules, supply,
emission, block reward, block time, proof of work, the wallet file and the
data folder are unchanged, and nodes on 1.1.1 to 1.1.6 stay fully compatible.

## Auto-lock

Until now an unlocked wallet locked itself as soon as the Core window lost
focus or was minimised, and after five minutes without input. Many of you
asked to type the password less often.

**Settings → Vault → Auto-lock** now offers:

| Choice | The wallet locks |
|---|---|
| **When I leave** (default) | when you switch to another app or minimise the window, and after 5 minutes without input — exactly as before |
| **5 min**, **15 min**, **1 hour** | after this long without input in the wallet; working in other windows does not lock it |
| **Never** | only when you lock it yourself or quit Core |

- **Lock wallet** and ⌘L (Ctrl+L on Windows and Linux) still lock it at once
  in every mode, and so does quitting Core.
- Your password still encrypts the wallet file on disk in every mode. The
  choice only decides how long the unlocked wallet stays open in memory
  while Core runs.
- With **Never**, anyone who can use your computer while Core is open can
  send your coins. Choose it only on a computer that only you use.
- The setting is stored in the data folder (`auto_lock`). If the file is
  missing or damaged, Core uses the default.

## Also in this release

These were contributed and reviewed since 1.1.6:

- **Wallet:** coin selection keeps only the 512 largest candidates instead of
  sorting every output. It picks the same coins as before and is faster for
  wallets with very many mining rewards.
- **P2P:** link-local, site-local and documentation IPv6 addresses, and
  IPv4-mapped private addresses, are no longer accepted as peer addresses.
- **Mobile library:** a malformed `scan_feed` page is rejected as a whole
  instead of silently skipping records. Outputs that belong to someone else,
  whatever their size, are still skipped normally.
- **Build:** the GPU mining backend is compiled only on macOS, Windows and
  Linux, so other targets build with CPU mining.
- **Tests:** recovery across a throttled devnet link, and recovery of a
  funded wallet from its words and from an old backup.

## Upgrading

Close Core completely before replacing the app or binary. Keep your 24 words
and an encrypted wallet backup, and never delete your data folder to update.
Nothing has to be migrated, and your auto-lock starts on the default.

## Build and verification

Official macOS arm64/Intel, Windows x64 and Linux x64 release artifacts are
built by GitHub Actions with `--locked`, gated by platform tests, and published
with SHA256 manifests and GitHub build provenance. Verify with
`scripts/check_release_provenance.py` or `gh attestation verify <file> --repo
Instinctes/nightfall`. Provenance is not Apple notarisation, Windows
Authenticode signing or an independent security audit.
