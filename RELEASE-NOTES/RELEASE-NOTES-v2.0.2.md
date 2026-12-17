# NIGHTFALLCOIN 2.0.2 — node hotfix before block 720,000

**Please update every node and miner before block 720,000.** 2.0.2 keeps the
2.0.0 network upgrade exactly as it is — same height, same rules — and closes
ways in which a single peer or request could tie up or crash a node: two found
by a second outside review of 2.0.1, one in the JSON parser. Nodes on 2.0.0,
2.0.1 and 2.0.2 agree on every block. None of the issues could create coins,
spend someone else's coins or reveal amounts or addresses.

Supply, emission, block reward, block time, proof of work, the wallet file and
the data folder are unchanged.

## Nodes

**No proof-of-work hash for blocks that cannot be a branch**
- A block that does not extend the tip is now checked cheaply first: its
  parent must be a recent block of ours or one already held as a branch.
  Until 2.0.1 any made-up parent still made the node compute a 32 MiB
  proof-of-work hash.
- A block claiming difficulty zero is treated as malformed and counts against
  the peer that sent it.
- Branch blocks a peer can make the node hash have their own budget.

**A made-up height can no longer stop mining**
- A peer could announce any height and repeat it, and a miner waited for
  blocks that never came. When nothing arrives for ten minutes while the
  node's own tip is current, it mines again. A node whose tip is really old
  still waits, so it does not fork itself off at an old difficulty.

**RPC**
- The RPC closes the connection at the first line that is not a request, so
  a browser's plain-text POST can no longer reach it through the HTTP
  wrapper.
- `status` and `get_utxo_root` return the UTXO root committed in the tip
  header instead of recomputing it over every unspent output under the node
  lock.

**JSON parser update (serde_json 1.0.157)**
- A crafted JSON request could exhaust the stack while being parsed into a
  generic value (RUSTSEC-2026-0650). The node's RPC and the public phone API
  parse request parameters that way, so one request could crash a node with
  a public light API. Two further serde_json advisories (RUSTSEC-2026-0649,
  -0659) concern features this code does not use; they are fixed by the same
  update.

**Smaller items**
- Signature nonces are wiped from memory after use.
- Release builds use a pinned Rust toolchain (1.98.0) on every platform.
- `scripts/check_release_provenance.py` now requires the release commit
  (`--commit`) and refuses provenance from any other commit that carried the
  same tag.

## Website and installers (already live)

- Every page, download and the wallet are only served over HTTPS; plain HTTP
  is redirected before any content.
- The browser wallet only accepts its own same-origin JSON requests.
- The Linux installers restart a running node on upgrade and check that the
  running process is the version just installed.
- The website is deployed with a pinned, lockfile-verified Wrangler.

## Thank you

Thanks to the reviewer of the 2.0.1 tag for a careful and well-documented
report.

## Upgrading

Close Core completely before replacing the app or binary. Node operators:
replace `nightfalld` and restart the service, then check
`nightfalld --version`. Keep your 24 words and an encrypted wallet backup,
and never delete your data folder to update.

## Build and verification

Official macOS arm64/Intel, Windows x64 and Linux x64 release artifacts are
built by GitHub Actions with `--locked`, gated by platform tests, and published
with SHA256 manifests and GitHub build provenance. Verify with
`scripts/check_release_provenance.py --commit <release commit>` or
`gh attestation verify <file> --repo Instinctes/nightfall --source-digest
<release commit>`. Provenance is not Apple notarisation, Windows Authenticode
signing or an independent security audit.
