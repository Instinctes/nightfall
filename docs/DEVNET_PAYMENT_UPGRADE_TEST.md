# Cross-release Devnet payment regression

## Purpose

This optional integration regression supplements release
compatibility validation with actual wallet payments
immediately before, at and after Devnet activation height 40.

It exercises mixed-release node synchronization, wallet
payments, invoice settlement, fee burning, persistence,
wallet rescanning and monetary supply verification.

No production code, consensus rules, emission rules
or project dependencies are changed.

The test-only manual miner uses production NodeHandle
with automatic background mining disabled.

## Reproduction

Requirements: Git, Python 3, Rust/Cargo and the normal
Nightfall build dependencies.

Run the following commands from the contribution checkout.

    set -eu

    SOURCE="$(pwd)"
    LAB="$(mktemp -d)"

    mkdir -p "$LAB/bin" "$LAB/results"

    OLD=bb41bf9469b1203e302a10061104780de797cc6b
    NEW=ed4c323a87aa1e8cabc6891bd82b9606dbb32c80

    REPO=https://github.com/Instinctes/nightfall.git

    export CARGO_TARGET_DIR="$LAB/target"
    export CARGO_BUILD_JOBS=2

    for REV in "$OLD" "$NEW"; do
        git init -q "$LAB/$REV"
        git -C "$LAB/$REV" fetch \
            --depth=1 "$REPO" "$REV"
        git -C "$LAB/$REV" checkout \
            --detach FETCH_HEAD
        test "$(git -C "$LAB/$REV" rev-parse HEAD)" = "$REV"
    done

    (
        cd "$LAB/$OLD"

        cargo build --locked --release \
            -p nightfall-node \
            --no-default-features \
            --bin nightfalld

        cp "$CARGO_TARGET_DIR/release/nightfalld" \
            "$LAB/bin/nightfalld-old"

        cargo build --locked --release \
            -p nightfall-wallet \
            --bin nightfall-wallet

        cp "$CARGO_TARGET_DIR/release/nightfall-wallet" \
            "$LAB/bin/nightfall-wallet-old"
    )

    (
        cd "$LAB/$NEW"

        mkdir -p crates/nightfall-node/examples

        cp "$SOURCE/crates/nightfall-node/examples/devnet_manual_miner.rs" \
            crates/nightfall-node/examples/

        cargo build --locked --release \
            -p nightfall-node \
            --no-default-features \
            --example devnet_manual_miner

        cp "$CARGO_TARGET_DIR/release/examples/devnet_manual_miner" \
            "$LAB/bin/devnet-manual-miner"

        cargo build --locked --release \
            -p nightfall-wallet \
            --bin nightfall-wallet

        cp "$CARGO_TARGET_DIR/release/nightfall-wallet" \
            "$LAB/bin/nightfall-wallet-new"
    )

    python "$SOURCE/scripts/test-devnet-payment-upgrade.py" \
        --old-node "$LAB/bin/nightfalld-old" \
        --old-wallet "$LAB/bin/nightfall-wallet-old" \
        --new-wallet "$LAB/bin/nightfall-wallet-new" \
        --manual-miner "$LAB/bin/devnet-manual-miner" \
        --old-commit "$OLD" \
        --new-commit "$NEW" \
        --output "$LAB/results"

    echo "Results: $LAB/results/report.json"

## Expected results

The regression must exit successfully and report
13 successful scenario checkpoints.

Payments must settle at heights 39, 40 and 41.

An unrelated invoice with the same amount must remain unpaid.

Both nodes must agree on committed chain state and
monetary accounting after each mined block.

Persistent state and wallet balances must remain
consistent after restart and full rescan.

## Operational notes

The harness creates disposable Devnet wallets and
temporary loopback nodes.

It does not use real funds or existing wallet files.

Keep generated test data private because it contains
disposable wallet seeds and local diagnostic logs.

Only publish reviewed, sanitized evidence.

The harness is intentionally release-specific.
No mandatory two-version build is added to CI.

The tested revisions are pinned rather than silently
replaced by newer releases.
