# NIGHTFALLCOIN 2.0.3 — nodes that split off find back

**Please update, above all if you mine.** 2.0.3 fixes a fault that let a mining
node drift onto a chain of its own while it was connected and looked healthy
([#141](https://github.com/Instinctes/nightfall/issues/141)). The rules of the
chain are unchanged: nodes on 2.0.0 to 2.0.3 agree on every block.

Supply, emission, block reward, block time, proof of work, the network format,
the wallet file and the data folder are unchanged.

## What went wrong

A seed hung up on every synced node after 30 seconds, and the node dialled
again. If it found a block in between, the seed never received that block. If
somebody else found one at the same height, the seed was now on another branch,
and from there:

- everything the miner sent was dropped, because its first block was missing;
- the seed did not ask for it, because a node only compared chains with peers
  *it* had dialled, and nobody can dial a miner behind a home router.

When the miner's branch had more work, the miner was right to stay on it. Both
sides kept going. After 500 blocks no node may switch any more, and only a
resync helped.

The fault is older than 2.0.2; 2.0.1 behaves the same. It became common when
the difficulty fell after block 720,000: a home miner now finds blocks often
enough to outrun the rest of the network for a while.

## Nodes

**Splits are resolved, whoever opened the connection**
- A node compares chains with every connected peer whose tip is not on its own
  chain, over the existing connection when it has to.
- After a reconnect, a node hands over the blocks the other side missed. That
  step existed, but a wrong condition kept it from ever running.
- A node with the heavier branch sends it to a peer it dialled, so a 2.0.3 miner
  can usually bring along a seed that still runs 2.0.2.
- Synced peers are only sent away when seats run short, not after 30 seconds.
- A block dated slightly ahead of your clock no longer discards the whole branch
  below it. Until 2.0.2 a slow clock could lock a node out for ten minutes at a
  time.

**A split that cannot be repaired is reported**
- When a peer has a heavier chain that parts from yours too far back, the node
  says so — in Core, in `status` (`dead_branch`, `fork_rewind`) and in the log —
  and stops mining there, because those coins do not exist on the network's
  chain. Until 2.0.2 Core could only show this on its start screen, and a node
  whose own chain was the taller one went on mining without a word. While a
  built-in seed is on your chain, no other peer can trigger this.
- On mainnet, a node that no peer has confirmed for 400 blocks pauses mining
  until one does. It can then still rejoin by itself. `status` shows the
  count as `unconfirmed_blocks`, and Core warns from 20 blocks on.

**One peer can no longer hold the others up**
- A made-up height stopped a miner for as long as honest peers kept sending
  blocks, because every block restarted the ten-minute limit added in 2.0.2.
  Each peer now has its own limit.
- A peer that is taller but has less work no longer pauses mining.
- A slow peer no longer occupies the only slot for switching chains, and new
  blocks on the losing branch no longer make a long switch start over.
- Pages of blocks that cannot connect are refused before their proof of work is
  computed.

**Quieter logs**
- A seed no longer dials its own name every two seconds.
- A peer stuck on an old branch is looked at again after 10 minutes, then at
  most hourly, instead of every 15 seconds.

## Core

- **Same chain as the seed?** compares the block at the seed's height. It used to
  compare only the two tips, so being one block apart was shown as "Different
  tip" although nothing was wrong.

## If your node is already on its own chain

Update first. If the split is at most 500 blocks deep, 2.0.3 settles it by
itself, usually within a minute of reaching a seed: both sides end up on the
branch with more work. If it is deeper, Core shows
**Stuck on a dead branch** and offers **Resync chain, keep wallet**; without
Core use `nightfalld recover-stalled-fork`. Your 24 words, wallet and payments on
the network's chain stay. Coins mined only on the split-off branch are lost: they
never existed for anyone else.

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
