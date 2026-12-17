# Network health and independent audit readiness

Status: proposed tooling and review scope; not an audit, release approval, or change to consensus.

## Purpose

The roadmap prioritizes independently operated infrastructure, network-health evidence, and outside review of critical assumptions. This contribution adds an optional read-only observer and a source inventory without altering the node, wallets, proof of work, retarget algorithm, emission, or release workflows. It uses Python 3.9+ standard library and Git, with no Rust build required.

## Network observations

Run from the repository root:

    python3 scripts/nightfall_assurance.py collect /path/to/health.jsonl
    python3 scripts/nightfall_assurance.py analyze /path/to/health.jsonl

The collector reads the official HTTPS network.json endpoint, checks mainnet genesis and reported status, and stores only selected public fields and the local Unix observation time. For an independent operator's freshly obtained equivalent status JSON, use:

    python3 scripts/nightfall_assurance.py collect /path/to/operator-health.jsonl --snapshot /path/to/status.json

Use a separate history for each source and a single writer per history. Do not mix the official endpoint with local status files or historical exports. Use synchronized clocks. Collect every five minutes if the operator chooses to schedule it locally; no scheduler is installed by this contribution. Keep the history outside the repository and rotate/archive it periodically, retaining at least eight days for the seven-day comparison. Do not store seeds, addresses, balances, RPC tokens, raw peer lists or private logs.

### Interpretation

- Comparisons select the nearest observation to 24 hours or seven days ago, within 25% of that interval. The actual elapsed time, sample count and maximum gap are included. These are endpoint estimates, not averages of difficulty over every block.
- Observed work rate is the reported cumulative work difference divided by wall-clock observation interval. It is not a direct measurement of physical hashrate or an independent verification of chainwork.
- A tip or observation older than 15 minutes is marked stale; timestamps are block-reported and clock skew can affect this classification. The limit is a proposed monitoring policy, not a consensus rule.
- Height/work regressions or conflicting same-height tips suppress the estimate. A reorganization between two increasing tips can remain undetected. The observer does not prove ancestry or validate PoW.
- A reported supply-invariant failure suppresses the window estimate and must be investigated privately; it is not proof of inflation.
- Missing history stays missing. No synthetic data, estimated miner count or fabricated mining distribution. Peer counts and reachable nodes are not a count of independent operators.

### Operational response to falling difficulty

1. Confirm with at least two independently operated full nodes on the same genesis; compare height, tip, cumulative work and observation time. Record divergence rather than averaging incompatible chains.
2. Compare both time windows, observed work rate, and block-production intervals against the documented 15-second target. Falling difficulty alone does not establish a retarget bug, hashrate collapse, or attack.
3. If lower observed work persists in both windows and independent sources agree, investigate miner availability, pool outages, version adoption, and reachability. Publish aggregate evidence and uncertainty without exposing operators.
4. Support independent seed operators and miners with the existing Node Kit, verified release instructions and the documented mining guides. Avoid directing all new miners to a dominant pool. Assess concentration only from attributable block/pool evidence with an explicit unknown share and a documented methodology.
5. Measure follow-up on the same windows and sources. A sustained increase in independently observed work and a healthier distribution of mining/operator participation are outcomes to verify, not values this script can manufacture.
6. If a consensus fault or exploitable condition is suspected, use SECURITY.md and isolated Devnet or private chain copies. Never test attacks against Mainnet.

Proposed acceptance: at least seven days of timestamped evidence, independent source comparison, documented gaps and concentration methodology before claiming sustained network improvement. No artificial difficulty floor, reward changes, or automatic mining.

## Independent audit handoff

For a clean, pinned revision:

    python3 scripts/nightfall_assurance.py inventory . HEAD

The output identifies the exact Git commit and tree, the digest of the recursive Git tree listing, and the digest of the committed Cargo.lock. It intentionally ignores uncommitted changes and marks CI and audit as unverified. It is not a source archive, signature, release attestation or proof of independent reproduction. Resolve HEAD to a full commit and communicate that exact revision. Record release binaries and their verified digests separately. Run tests only on reviewed code in an isolated environment.

### Required review workstreams and acceptance evidence

| Workstream | Review questions / evidence required |
| --- | --- |
| Cryptography | Independent protocol and implementation review of transcript binding, authorization, range proofs, kernel/commitment equations, key derivation and secret handling; external vectors and negative tests. |
| Consensus and PoW | Review difficulty and timestamp validation, activation boundaries, chainwork selection, reorganization limits, checkpoint assumptions and version interoperability; independent multi-node regressions and malformed-input cases. |
| Monetary integrity | Re-derive issuance, maturity, fee burn and supply equations from the specification; verify boundary cases and independent replay or independently implemented checks. |
| Transaction and wallet | Review construction, validation, replay protection, recovery, scan/persistence and payment settlement; no real user seeds or funds. |
| Storage and networking | Review untrusted framing, resource ceilings, peer synchronization, persistence and recovery; isolated fault-injection tests. |
| Build and dependencies | Review locked dependency graph by target and features, RustSec/OSV findings and documented exceptions; independently reproduce or verify release artifacts and provenance. |
| Privacy | Review stated threat model, transaction graph leakage, metadata, network relay and wallet/RPC trust boundaries; document known limits. |

### Evidence register (one record per workstream or finding)

Record review ID, exact commit and relevant binary digests, reviewer and organization, declared conflicts, scope and excluded areas, methodology, evidence references, severity and disposition, remediation commit, independent retest result and residual risk. Keep sensitive reproductions out of public issues and out of the evidence committed to Git. Use SECURITY.md for reporting and coordinated disclosure.

### Audit completion gates

- Project owner and external reviewer agree on scope, access, funding and conflict-of-interest terms before any audit date is announced.
- Reviewer is independent of the implementation, has relevant cryptography/consensus expertise, and controls their own methodology and environment.
- Exact revision and release targets are pinned; scope changes are recorded and re-evaluated.
- Review report documents all workstreams, methods, limitations, findings and severity. Critical/high findings require remediation and independent retest before a positive security recommendation. Other residual risks must be explicitly documented and accepted by the responsible parties.
- Publish a responsibly disclosed report or summary agreed with the reviewer and maintainer. Record the audited revision, date and remaining limitations. A materially different release requires a scoped delta review.

No auditor has been engaged or funded by this PR. No independent audit has been performed. Automated evidence and CI do not satisfy these gates.

## Tests

    python3 -m unittest discover -s scripts -p 'test_nightfall_assurance.py' -v

Synthetic fixtures test missing history, time-window estimates, stale data, incorrect genesis, invalid input, discontinuities, reported supply failure, duplicate observation times, bounded input and immutable committed inventory. They do not prove Mainnet safety or replace the review workstreams.

## References

- https://nightfallcoin.org/roadmap/
- https://nightfallcoin.org/network.json
- https://nightfallcoin.org/whitepaper/
- [Protocol specification](SPEC.md)
- [Operator guide](MAINNET.md)
- [Security policy](../SECURITY.md)
