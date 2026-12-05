//! Refuse a nightly build on x86_64 unless asked for explicitly.
//!
//! curve25519-dalek 4.1.x switches itself to its AVX-512 backend when it is
//! compiled with a nightly compiler and the CPU has AVX-512 IFMA. That backend
//! can compute a wrong scalar multiplication with an attacker-chosen point
//! (RUSTSEC-2026-0620). For a node that verifies range proofs and signatures
//! that is a way to disagree with the network about which blocks are valid.
//! Official builds use stable Rust, which never selects that backend.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=NIGHTFALL_ALLOW_NIGHTLY_DALEK");
    println!("cargo:rerun-if-env-changed=RUSTC");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if arch != "x86_64" || std::env::var_os("NIGHTFALL_ALLOW_NIGHTLY_DALEK").is_some() {
        return;
    }
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let Ok(out) = Command::new(rustc).arg("-vV").output() else {
        return;
    };
    let version = String::from_utf8_lossy(&out.stdout);
    let nightly = version
        .lines()
        .find_map(|l| l.strip_prefix("release: "))
        .is_some_and(|r| r.contains("nightly") || r.contains("-dev"));
    if nightly {
        panic!(
            "NIGHTFALLCOIN must not be built with a nightly compiler on x86_64: \
             curve25519-dalek 4.1 would select its AVX-512 backend, which can \
             compute wrong results (RUSTSEC-2026-0620). Use the stable toolchain \
             (rust-toolchain / cargo +1.98.0). Override only for testing with \
             NIGHTFALL_ALLOW_NIGHTLY_DALEK=1."
        );
    }
}
