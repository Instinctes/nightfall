# Network Health Observatory

## Roadmap alignment

Phase 1 of the public network health proposal.

The implementation provides reproducible observations
from public aggregate network data without accessing
wallet files, private keys or individual peer addresses.

## Scope

- Strict public status schema validation.
- Mainnet identity and protocol validation.
- Reported monetary arithmetic checks.
- Stale tip observations.
- Height rollback and replacement observations.
- Estimated intervals between reported tips.
- Sanitized peer version aggregates.
- Optional aggregate mining concentration analysis.
- Explicit uncertainty and missing-data reporting.
- Static JSON and HTML output.
- Offline regression tests.

## Run

    python3 scripts/test_network_health.py

    python3 scripts/network_health.py \
      --output /tmp/nightfall-health \
      --samples 3 \
      --interval 30

The sampling operation reads public network data over
HTTPS. The endpoint can observe the usual connection
metadata. The tool does not upload observation reports.

## Optional pool aggregates

Use --pool-file with an independently collected
aggregate JSON object:

    {
      "start_height": 901,
      "end_height": 1000,
      "pools": {
        "ExamplePool": 34
      }
    }

Only use public pool labels. Never supply wallet
addresses, miner identities or IP addresses.

The example is synthetic and is not network evidence.

All counts must describe the same inclusive block
window. Unattributed blocks remain explicitly unknown.

Block attribution is not a direct measurement of
hashrate. The tool does not authenticate pool claims.

Warning thresholds are proposed operational policy:

- WARNING: at least one third of the window.
- CRITICAL: at least one half of the window.
- INCONCLUSIVE: attribution gaps prevent an assessment.
- UNKNOWN: no usable aggregate input.

These thresholds do not establish attack probability.

## Trust boundaries

A status response from the public endpoint is not an
independent validation of the blockchain.

The supply arithmetic check is not a cryptographic
supply proof.

Reported peers do not establish operator diversity.

A changed tip may indicate a reorganization, stale
data or another source inconsistency.

A reported block interval uses miner timestamps and
is not an exact measurement of network latency.

A successful process exit means a report was generated,
not that the network is safe.

No report is automatically uploaded.

## Consensus impact

None.

No changes to emission, consensus, wallet formats,
cryptography, proof of work or P2P behavior.

## Remaining work

- Reviewed public pool attribution source.
- Independently operated status sources.
- Historical observations and longer-window statistics.
- Review before integration into the public website.

## License

MIT OR Apache-2.0, matching the upstream project.

## Reproducible observation evidence

Reports retain all normalized successful observations
and their local observation timestamps.

No additional network request is needed to reproduce
the assessment:

    python3 scripts/network_health.py \
      --replay /tmp/nightfall-health/health.json

Replay validates the internal consistency of the
report and recomputes its derived fields.

Replay currently supports reports without external
pool attribution and with at least one valid sample.

A successful replay does not authenticate the
source, observation timestamps or underlying chain.

It cannot detect a forged set of observations if
the entire report has been consistently regenerated.

The report contains no wallet addresses, private
keys or individual peer addresses.
