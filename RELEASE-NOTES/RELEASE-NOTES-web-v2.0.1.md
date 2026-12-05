# NIGHTFALL Web Wallet 2.0.1

The browser wallet built from the 2.0.1 code. **Recommended before block
720,000**: from that height a valid output on the chain may carry up to 256
bytes of data. The 1.1.0 module refused a whole scan page when any output in it
was not exactly 120 bytes long, so one such output from anyone would stop the
browser wallet's scan from that block on.

- Outputs that are not this wallet's are no longer checked for a data length;
  they simply do not decrypt.
- Scan pages the node serves shorter than asked for (its size budget) are
  anchored and continued from where they end, instead of stopping the sync.
- GitHub builds locked dependencies with Rust 1.98.0 / wasm-bindgen 0.2.100,
  exercises real WASM and native/browser backup interoperability, and publishes
  checksum manifests plus signed build provenance for the exact deployment bytes.

The site deploys the module under its own versioned path and preserves the old
module for already-open tabs. Domain, IndexedDB identity, encrypted format and
recovery seed derivation are unchanged; existing wallets do not need to be
recreated. This remains a light wallet trusting node-provided chain data, not
an independently audited or PoW-verifying client.
