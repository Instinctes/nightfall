# NIGHTFALLCOIN 2.0.1 — security update before block 720,000

**Please update every node, miner, pool and wallet before block 720,000.**
2.0.1 keeps the 2.0.0 network upgrade exactly as it is — same height, same
rules — and closes the issues an outside review of 2.0.0 found. Nodes on 2.0.0
and 2.0.1 agree on every block. None of the issues could create coins, spend
someone else's coins or reveal amounts or addresses.

Supply, emission, block reward, block time, proof of work, the wallet file and
the data folder are unchanged.

## Nodes

**Compact network messages**
- Reading and writing the compact format no longer builds a generic tree
  with about 32 bytes of memory for every byte received. The message is
  converted as text, uses at most twice its own size, and all peers together
  share one memory budget for it.
- A real text that starts with `hex:` is no longer mistaken for bytes.
- Block pages for a compact peer are measured in the compact format, so a
  large historical block that only fits compact is still served.

**Relay fee at the upgrade height**
- The relay floor is checked again at the moment a transaction is stored,
  against the tip that is current then, and before an already-known payment
  is acknowledged.
- When the next block is the first under the floor, payments below it leave
  the mempool instead of being relayed or mined as if accepted.

**Less work under the node lock**
- Input signatures are verified without the lock; under it the node only
  confirms the inputs still resolve to the keys that were checked.
- After a reorg the mempool is rechecked against the new chain without
  verifying proofs again.
- An output with more data than the next block allows is refused before any
  proof is checked.
- The RPC `get_blocks` reply is bounded to about a megabyte and built without
  the lock; `mine_one` drops unusable mempool entries like the miner does.

**RPC on a public address needs a token**
- `NF_ALLOW_PUBLIC_RPC=1` alone no longer opens the RPC to the network. It
  also needs `NF_RPC_TOKEN` (32 characters or more), and every request must
  carry `"auth": "<token>"`. A loopback RPC is unchanged; the CLI wallet and
  the till send the token when `NF_RPC_TOKEN` is set.

## Wallets

- **Browser and phone scans** no longer stop at a valid output with a data
  length other than 120 bytes. From block 720,000 an output may carry up to
  256 bytes, and one such output from anyone used to stop every browser scan
  behind it.
- **A send is only confirmed** when its own outputs are on the chain. If its
  coins were spent by another transaction, it is shown as failed.
- **The phone and the CLI wallet** record a payment before sending it, and
  check that the node's answer is for that payment. A refused payment gives
  its coins back; an unanswered one stays pending and is offered again.
- **The phone wallet** scans in anchored pages like the browser wallet, so a
  reorg below the scan position is noticed. A wallet scanned by an older
  version is rescanned once from its birth height.
- **Air** refuses to sign a request whose fee the network will not relay,
  before anything is reserved.
- **New wallet folders** and wallet database files are owner-only from the
  first byte.
- **iPhone**: the wallet folder is excluded from backups and encrypted while
  the phone is locked.
- **TLS**: the phone wallet and the website talk to the seed over HTTPS. The
  bundled TLS libraries are updated (rustls 0.23.48, rustls-webpki 0.103.17,
  webpki-roots 1.0.12), and so is `url` (2.5.9).
- **Building from source** with a nightly compiler on x86_64 is refused: the
  curve library would then pick a code path with a known arithmetic bug
  (RUSTSEC-2026-0620). Official builds use stable Rust and never did.

## Website and downloads

- The old 0.9.5 browser wallet no longer creates or restores wallets; it kept
  the recovery words unencrypted. Existing users are pointed to the move to
  the encrypted Web Wallet.
- Linux installers taken from an older release tag stop before building and
  point to the current installer.
- Release workflows use pinned action versions, and every pull request is
  checked against the RustSec advisory database.

## Thank you

Thanks to the reviewer of the 2.0.0 tag for a careful, reproducible report.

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
