#!/usr/bin/env bash
#
# Install nightfalld as an always-on mainnet seed node on Linux (systemd).
#
# A seed node solves one problem: a fresh install has no way to find the
# network. Without one, a new miner silently builds a private chain and loses
# everything the moment it finally connects to someone — which has already
# happened on this network, twice.
#
# A VPS is the right home for this rather than a machine at home or in an
# office. Both of those sit behind NAT, and the failure that produced two
# irreconcilable chains was exactly that: two miners who could not reach each
# other. A public IPv4 with no NAT removes the entire class of problem.
#
# What this sets up:
#   - a dedicated unprivileged user that owns nothing else
#   - a hardened systemd unit: restarts on failure, read-only filesystem,
#     no privilege escalation, no access to anything but its own data
#   - a genesis check before the service is ever enabled
#
# The node does NOT mine and holds no keys. A seed whose operator earns block
# rewards has an incentive to be selective about what it relays; this one has
# nothing to gain from lying, which is the only reason to trust it more than
# any other stranger.
#
# Usage, as root on a fresh Debian or Ubuntu box:
#
#   curl -fsSL https://raw.githubusercontent.com/Instinctes/nightfall/main/scripts/install-seed-node-linux.sh -o install.sh
#   less install.sh          # read it. never pipe an install script into a shell
#   bash install.sh
#
# Undo:
#   systemctl disable --now nightfall-seed
#   rm /etc/systemd/system/nightfall-seed.service
#   userdel -r nightfall

set -euo pipefail

SERVICE="nightfall-seed"
NF_USER="nightfall"
NETWORK="mainnet"
P2P_PORT=17891
RPC_PORT=17881
DATADIR="/var/lib/nightfall"
BINDIR="/usr/local/bin"
REPO="https://github.com/Instinctes/nightfall"
# Bump both together after a reviewed Core release.
# Refuse a moved or unexpected release tag.
NIGHTFALL_RELEASE_TAG="v2.0.1"
NIGHTFALL_RELEASE_SHA="bb41bf9469b1203e302a10061104780de797cc6b"
EXPECTED_GENESIS="061a052d49607ff8f4b306c75d622ebd230cff4ec3a45a6dffc2f7738d4b20de"

die() { printf '\033[31merror:\033[0m %s\n' "$1" >&2; exit 1; }
info() { printf '\033[36m==>\033[0m %s\n' "$1"; }
warn() { printf '\033[33mnote:\033[0m %s\n' "$1"; }

ALLOW_OLDER=0
for arg in "$@"; do
    case "$arg" in
        --allow-older) ALLOW_OLDER=1 ;;
        *) die "unknown argument: $arg" ;;
    esac
done

[ "$(id -u)" -eq 0 ] || die "run this as root"
command -v systemctl >/dev/null || die "this script targets systemd; adapt it for other init systems"

# ---------------------------------------------------------------- toolchain --

if ! command -v cargo >/dev/null; then
    info "installing build dependencies"
    if command -v apt-get >/dev/null; then
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq build-essential pkg-config libssl-dev git curl ca-certificates
    elif command -v dnf >/dev/null; then
        dnf install -y -q gcc gcc-c++ make pkgconf-pkg-config openssl-devel git curl
    else
        die "unsupported package manager — install a C toolchain, git and rustup by hand"
    fi

    info "installing rust"
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
fi
command -v cargo >/dev/null || die "cargo still not on PATH"

# A copy of this script taken from an older release tag pins that older
# release. Before building, compare the pin with the release the project
# currently publishes and stop on a mismatch (audit U01): a node on an old
# release stops following the network at the next upgrade height.
CURRENT_STABLE="$(curl -fsSL --max-time 15 https://nightfallcoin.org/releases.json 2>/dev/null \
    | tr -d ' \n' | sed -n 's/.*"stable":"\([0-9][0-9.]*\)".*/\1/p')" || CURRENT_STABLE=""
if [ -z "$CURRENT_STABLE" ]; then
    warn "could not read the current release from nightfallcoin.org — building the pinned $NIGHTFALL_RELEASE_TAG"
elif [ "v$CURRENT_STABLE" != "$NIGHTFALL_RELEASE_TAG" ]; then
    if [ "$ALLOW_OLDER" -eq 1 ]; then
        warn "this installer pins $NIGHTFALL_RELEASE_TAG, the current release is v$CURRENT_STABLE (--allow-older given)"
    else
        die "this installer pins $NIGHTFALL_RELEASE_TAG, but the current release is v$CURRENT_STABLE. Download the current installer from https://nightfallcoin.org/scripts/ (or pass --allow-older if you really mean the old one)."
    fi
fi

# -------------------------------------------------------------------- build --

# Compiling this workspace needs more memory than the cheapest VPS tiers have.
# rustc holds a whole crate's IR in memory, and curve25519-dalek, bulletproofs
# and argon2 are not small. On a 1 GB box the linker gets killed by the OOM
# reaper partway through, which surfaces as a build that stops with no error
# worth reading.
#
# Two cheap fixes rather than making people buy a larger machine for a process
# that will idle at a few dozen megabytes once it is running: temporary swap,
# and one codegen job at a time.
TOTAL_MB=$(awk '/MemTotal/ {print int($2/1024)}' /proc/meminfo)
info "memory: ${TOTAL_MB} MB"

SWAPFILE=""
SWAP_PATH=""
BUILD=""

# Only clean up objects created by this invocation. A fixed shared swap path
# can refer to another operator's active swap or a pre-existing file.
cleanup() {
    local remove_swap=1
    if [ -n "$SWAPFILE" ]; then
        if ! swapoff "$SWAPFILE" 2>/dev/null; then
            warn "temporary swap is still active; preserving $SWAPFILE for manual swapoff"
            remove_swap=0
        fi
    fi
    if [ -n "$SWAP_PATH" ] && [ "$remove_swap" -eq 1 ]; then
        rm -f -- "$SWAP_PATH"
    fi
    if [ -n "$BUILD" ]; then
        rm -rf -- "$BUILD"
    fi
}
trap cleanup EXIT

if [ "$TOTAL_MB" -lt 2048 ]; then
    SWAP_PATH="$(mktemp /var/tmp/nightfall-build.XXXXXXXX.swap)" \
        || die "could not create an isolated temporary swapfile"
    info "adding 2 GB temporary swap for the build"
    if fallocate -l 2G "$SWAP_PATH" 2>/dev/null \
        || dd if=/dev/zero of="$SWAP_PATH" bs=1M count=2048 status=none; then
        if mkswap "$SWAP_PATH" >/dev/null 2>&1 \
            && swapon "$SWAP_PATH" 2>/dev/null; then
            SWAPFILE="$SWAP_PATH"
        else
            warn "could not enable swap — the build may run out of memory"
        fi
    else
        warn "could not allocate swap — the build may run out of memory"
    fi
fi

BUILD="$(mktemp -d)"

info "fetching source"
git clone --depth 1 --branch "$NIGHTFALL_RELEASE_TAG" "$REPO" "$BUILD/nightfall" >/dev/null 2>&1 \
    || die "clone failed — check network access to github.com"

SOURCE_REV="$(git -C "$BUILD/nightfall" rev-parse --verify HEAD)" \
    || die "could not identify source revision"
[ "$SOURCE_REV" = "$NIGHTFALL_RELEASE_SHA" ] || die "release tag does not match pinned commit"
LOCK_SHA="$(sha256sum "$BUILD/nightfall/Cargo.lock" | awk '{print $1}')" \
    || die "could not hash Cargo.lock"
info "source commit: $SOURCE_REV"
info "Cargo.lock SHA256: $LOCK_SHA"

JOBS=1
[ "$TOTAL_MB" -ge 4096 ] && JOBS=$(nproc)
info "building with $JOBS job(s) — several minutes on a small VPS"
( cd "$BUILD/nightfall" && cargo build --locked --release -j "$JOBS" -p nightfall-node ) \
    || die "build failed — if it was killed without an error, it ran out of memory"

install -m 0755 "$BUILD/nightfall/target/release/nightfalld" "$BINDIR/nightfalld"
info "installed $BINDIR/nightfalld"

# --------------------------------------------------------------------- user --

if ! id -u "$NF_USER" >/dev/null 2>&1; then
    # No login shell and no home worth having: this account exists to own one
    # directory and run one process.
    # No skel: a data directory should not accumulate .bashrc and .profile for
    # an account that cannot log in.
    useradd --system --shell /usr/sbin/nologin --home-dir "$DATADIR" \
            --no-create-home "$NF_USER"
    info "created user $NF_USER"
fi
install -d -o "$NF_USER" -g "$NF_USER" -m 0750 "$DATADIR"

# ------------------------------------------------------------------ genesis --

if [ ! -e "$DATADIR/chain-meta.json" ]; then
    info "initialising $NETWORK chain"
    sudo -u "$NF_USER" "$BINDIR/nightfalld" --network "$NETWORK" --datadir "$DATADIR" init >/dev/null
fi

# `init` labels this line "genesis_hash", `status` labels it "genesis".
# Anchoring at the start of the line matches whichever is being read — the
# earlier pattern looked for "genesis_hash" in `status` output and therefore
# never matched, which surfaced as "the node did not start" when the node had
# started perfectly well.
ACTUAL="$(sudo -u "$NF_USER" "$BINDIR/nightfalld" --network "$NETWORK" --datadir "$DATADIR" status 2>/dev/null \
    | awk '/^genesis/ {print $NF; exit}')"
[ -n "$ACTUAL" ] || die "could not read the genesis hash back — the node did not start"
if [ "$ACTUAL" != "$EXPECTED_GENESIS" ]; then
    die "genesis mismatch — this node would serve a different chain
  expected: $EXPECTED_GENESIS
  got:      $ACTUAL
A seed on the wrong chain peers with nobody while appearing to work.
Delete $DATADIR and re-run, or update EXPECTED_GENESIS if the protocol moved."
fi
info "genesis verified"

# ------------------------------------------------------------------ service --

cat > "/etc/systemd/system/$SERVICE.service" <<UNIT
[Unit]
Description=NIGHTFALLCOIN seed node ($NETWORK)
Documentation=$REPO/blob/main/docs/MAINNET.md
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$NF_USER
Group=$NF_USER

# The RPC is an administrative interface with no authentication. Binding it
# anywhere but loopback is how a node gets taken over; mine_one alone is a
# denial-of-service button. Mobile clients get a separate, narrow HTTPS
# surface in front of this — see docs/MOBILE.md.
ExecStart=$BINDIR/nightfalld \\
    --network $NETWORK \\
    --datadir $DATADIR \\
    run \\
    --listen 0.0.0.0:$P2P_PORT \\
    --rpc-listen 127.0.0.1:$RPC_PORT \\
    --introducer

Restart=always
# Do not respawn faster than this. A node that crashes on a corrupt block file
# would otherwise spin the CPU restarting forever.
RestartSec=30

# It parses untrusted bytes from strangers all day, so give it as little as it
# can work with.
NoNewPrivileges=true
PrivateTmp=true
PrivateDevices=true
ProtectSystem=strict
ProtectHome=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
ProtectClock=true
ProtectHostname=true
RestrictSUIDSGID=true
RestrictRealtime=true
RestrictNamespaces=true
LockPersonality=true
MemoryDenyWriteExecute=true
RestrictAddressFamilies=AF_INET AF_INET6
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM
ReadWritePaths=$DATADIR

# journald handles rotation, so an unattended node cannot fill the disk.
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
UNIT

systemctl daemon-reload
systemctl enable "$SERVICE" >/dev/null 2>&1
# An upgrade must replace the running process, not only the file on disk:
# `enable --now` leaves a running service on the old binary (audit NF-H-04).
systemctl restart "$SERVICE"
info "service enabled"

# ----------------------------------------------------------------- firewall --

if command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q "Status: active"; then
    ufw allow "$P2P_PORT/tcp" >/dev/null && info "opened $P2P_PORT/tcp in ufw"
elif command -v firewall-cmd >/dev/null && firewall-cmd --state >/dev/null 2>&1; then
    firewall-cmd --permanent --add-port="$P2P_PORT/tcp" >/dev/null
    firewall-cmd --reload >/dev/null
    info "opened $P2P_PORT/tcp in firewalld"
else
    warn "no active firewall detected — make sure $P2P_PORT/tcp is reachable, \
including in your provider's own firewall, which is separate from the one on this host"
fi

sleep 5
systemctl is-active --quiet "$SERVICE" \
    || die "service did not stay up — journalctl -u $SERVICE -n 50"

# The process that is running must be the binary just installed, at the
# pinned release — not a survivor of the previous version.
MAIN_PID="$(systemctl show -p MainPID --value "$SERVICE")"
[ -n "$MAIN_PID" ] && [ "$MAIN_PID" != "0" ] || die "could not find the running $SERVICE process"
cmp -s "/proc/$MAIN_PID/exe" "$BINDIR/nightfalld" \
    || die "the running $SERVICE is not the binary just installed — restart it: systemctl restart $SERVICE"
RUNNING_VERSION="$("$BINDIR/nightfalld" --version 2>/dev/null | awk '{print $2}')"
[ "v$RUNNING_VERSION" = "$NIGHTFALL_RELEASE_TAG" ] \
    || die "installed nightfalld reports $RUNNING_VERSION, expected ${NIGHTFALL_RELEASE_TAG#v}"
info "running: nightfalld $RUNNING_VERSION (pid $MAIN_PID)"

PUBLIC_IP="$(curl -fsS --max-time 10 https://api.ipify.org 2>/dev/null || echo '<this-machine>')"

cat <<NEXT

  Seed node running.

  Status    systemctl status $SERVICE
  Logs      journalctl -u $SERVICE -f
  Chain     sudo -u $NF_USER $BINDIR/nightfalld --network $NETWORK --datadir $DATADIR status

  One step left, and it cannot be done from here: point the DNS name at this
  machine.

      seed.nightfallcoin.org.   A   $PUBLIC_IP

  Then verify from somewhere else — this box will always reach itself:

      nc -vz seed.nightfallcoin.org $P2P_PORT

  A seed that does not answer is not harmless. Nodes log the failed dial and
  carry on, but new installs then find nobody, mine alone, and lose the work
  when they eventually connect. Check it now and then.

NEXT
