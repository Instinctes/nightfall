# Cross-release Devnet state compatibility

This regression exercises persistent state and snapshot
compatibility between a release and the one before it:
by default Nightfall 2.0.3 and 2.0.2.

It complements network compatibility testing with a
standalone and repeatable offline storage scenario.

## Coverage

- Existing data-directory upgrade.
- Snapshot import from the old into the new version.
- Devnet activation boundary at height 40.
- Post-activation chain-state comparison.
- Snapshot import from the new into the old version.
- Repeated version changes.
- Fresh process reads.
- Node-reported UTXO root and supply-proof consistency.

No consensus rules, emission parameters, wire formats,
production node behavior or wallet code are changed.

## Tested revisions

2.0.1, baseline for 2.0.2:

    bb41bf9469b1203e302a10061104780de797cc6b

2.0.2 candidate:

    ed4c323a87aa1e8cabc6891bd82b9606dbb32c80

2.0.2 as released, baseline for 2.0.3:

    a3e8225

Build the nightfalld binary from each revision:

    cargo build --locked --release -p nightfall-node --bin nightfalld

Keep the binaries at separate paths.

Run the Python harness self-test:

    python3 scripts/check_release_state_compatibility.py --self-test

Run the regression:

    python3 scripts/check_release_state_compatibility.py \
        --old /path/to/nightfalld-2.0.2 \
        --new /path/to/nightfalld-2.0.3 \
        --repeats 3 \
        --report evidence.json

The binaries must report these versions. For another pair
add --old-version and --new-version.

Optional provenance environment variables:

- NF_OLD_COMMIT
- NF_NEW_COMMIT
- NF_OLD_LOCK_SHA
- NF_NEW_LOCK_SHA
- NF_RUST_VERSION
- NF_CARGO_VERSION

## Expected results

Three successful trials produce 24 completed scenario
checkpoints and a machine-readable JSON report.

The harness exits nonzero when a check fails.

## Limitations

This is a release-specific, single-host offline Devnet
regression using disposable data directories.

The UTXO root and supply-proof status are obtained
through the node CLI and are not independently
recomputed by the Python harness.

This does not replace real-socket interoperability
tests, transaction tests or cryptographic review.

Successful execution is not a mainnet deployment
recommendation or a general downgrade guarantee.

No mandatory two-version build is added to CI.
