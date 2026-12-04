#!/usr/bin/env bash
# OFFLINE MAINTAINER TOOL. Never run on a live datadir.
# Usage:
# scripts/make-checkpoint-bootstrap.sh --datadir OFFLINE_ARCHIVE --out OUTPUT

set -Eeuo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
DATADIR=""
OUT=""

while (( $# )); do
  case "$1" in
    --datadir)
      [[ $# -ge 2 ]] || exit 2
      DATADIR="$2"
      shift 2
      ;;
    --out)
      [[ $# -ge 2 ]] || exit 2
      OUT="$2"
      shift 2
      ;;
    *)
      printf 'Unknown parameter: %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

[[ -n "$DATADIR" && -n "$OUT" ]] || {
  echo 'Require --datadir and --out' >&2
  exit 2
}

[[ -d "$DATADIR" && -f "$DATADIR/blocks.bin" ]] || {
  echo 'An offline full blocks.bin is required' >&2
  exit 1
}

DATADIR="$(cd "$DATADIR" && pwd -P)"

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd -P)"

[[ "$OUT" != "$DATADIR" ]] || {
  echo 'Output must not equal the datadir' >&2
  exit 1
}

[[ "$OUT" != "$DATADIR"/* ]] || {
  echo 'Output must not be inside the datadir' >&2
  exit 1
}

# Do not overwrite assets from a previous publication attempt.
python3 - "$OUT" <<'PYEMPTY'
from pathlib import Path
import sys
if any(Path(sys.argv[1]).iterdir()):
    raise SystemExit('Use a new, empty output directory')
PYEMPTY

WORK="$(mktemp -d "$OUT/.checkpoint-work.XXXXXX")"
trap 'rm -rf -- "$WORK"' EXIT
SOURCE="$WORK/source"
PUBLISH="$WORK/publish"
mkdir "$SOURCE" "$PUBLISH"

# Capture the two chain files under the same advisory lock as the node.
# Do not copy install-id, wallet files, or a recovery journal. The fresh
# staging installation must independently validate the archived blocks.
python3 - "$DATADIR" "$SOURCE" <<'PYCOPY'
import fcntl
import json
import os
import shutil
import stat
import sys
from pathlib import Path

src, dst = map(Path, sys.argv[1:])
flags = os.O_NOFOLLOW | os.O_NONBLOCK
lock = os.open(src / '.nightfall-lock', os.O_RDWR | os.O_CREAT | flags, 0o600)
try:
    info = os.fstat(lock)
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise SystemExit('Unsafe source lock')
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    for name in ('.recovery-journal.json', '.checkpoint-import-in-progress'):
        if os.path.lexists(src / name):
            raise SystemExit('Interrupted source recovery: ' + name)
    for name in ('chain-meta.json', 'blocks.bin'):
        fd = os.open(src / name, os.O_RDONLY | flags)
        with os.fdopen(fd, 'rb') as source:
            before = os.fstat(source.fileno())
            if not stat.S_ISREG(before.st_mode) or before.st_nlink != 1:
                raise SystemExit('Source must be a regular, independent copy: ' + name)
            with (dst / name).open('xb') as target:
                shutil.copyfileobj(source, target, 1024 * 1024)
                target.flush()
                os.fsync(target.fileno())
            after = os.fstat(source.fileno())
            current = os.stat(src / name, follow_symlinks=False)
            def identity(item):
                return (item.st_dev, item.st_ino, item.st_size,
                        item.st_mtime_ns, item.st_ctime_ns, item.st_nlink)
            if identity(before) != identity(after) or identity(after) != identity(current):
                raise SystemExit('Source changed during capture: ' + name)
finally:
    os.close(lock)

meta = json.loads((dst / 'chain-meta.json').read_text(encoding='utf-8'))
if meta.get('pruned') is not False or meta.get('first_height', 0) != 0:
    raise SystemExit('A complete unpruned source is required')
if meta.get('network') != 'mainnet':
    raise SystemExit('Only mainnet is eligible')
# A fresh staging installation must never reuse the source validation id.
meta['validated_by'] = ''
(dst / 'chain-meta.json').write_text(json.dumps(meta), encoding='utf-8')
PYCOPY

"$ROOT/scripts/make-chain-bootstrap.sh" \
  --datadir "$SOURCE" \
  --out "$PUBLISH"

manifests=("$PUBLISH"/nightfall-chain-*.json)
[[ ${#manifests[@]} -eq 1 && -f "${manifests[0]}" ]] || {
  echo 'Expected exactly one archive manifest' >&2
  exit 1
}
ARCHIVE_MANIFEST="${manifests[0]}"
ARCHIVE="${ARCHIVE_MANIFEST%.json}.bin"
BASE="${ARCHIVE_MANIFEST%.json}"
DATE="${BASE: -10}"
TMP="$WORK/checkpoint.bin"

REPORT="$(cd "$ROOT" && cargo run --locked --release \
  -p nightfall-node -- \
  --network mainnet \
  --datadir "$SOURCE" \
  export-checkpoint-snapshot \
  --out "$TMP")"

printf '%s\n' "$REPORT"

PIN="$(printf '%s\n' "$REPORT" |
  sed -n 's/^checkpoint\.\.*[[:space:]]*//p' |
  tail -n 1)"

[[ "$PIN" =~ ^[0-9]+$ ]] || {
  echo 'Could not determine compiled checkpoint pin' >&2
  exit 1
}

# Replaying the staged archive must not have repaired or changed the bytes
# that will actually be published.
cmp -s "$SOURCE/blocks.bin" "$ARCHIVE" || {
  echo 'Validated source differs from the publication archive' >&2
  exit 1
}
SNAP="$PUBLISH/nightfall-checkpoint-${PIN}-${DATE}.bin"

[[ ! -e "$SNAP" ]] || {
  echo 'Refusing to overwrite an existing checkpoint' >&2
  exit 1
}

mv "$TMP" "$SNAP"

python3 - "$ARCHIVE_MANIFEST" "$SNAP" "$PUBLISH/bootstrap.json" "$PIN" <<'PYMAN'
import hashlib
import json
import os
import sys
from pathlib import Path

archive = Path(sys.argv[1])
snap = Path(sys.argv[2])
out = Path(sys.argv[3])
pin = int(sys.argv[4])

manifest = json.loads(archive.read_text(encoding='utf-8'))

digest = hashlib.sha256()

with snap.open('rb') as source:
    for chunk in iter(lambda: source.read(1024 * 1024), b''):
        digest.update(chunk)

size = snap.stat().st_size

if not 0 < size <= 512 * 1024 * 1024:
    raise SystemExit('Checkpoint size outside importer limit')

manifest['checkpoint'] = {
    'height': pin,
    'file': snap.name,
    'bytes': size,
    'sha256': digest.hexdigest(),
}

temporary = out.with_suffix('.tmp')

with temporary.open('w', encoding='utf-8') as target:
    json.dump(manifest, target, indent=2, sort_keys=True)
    target.write('\n')
    target.flush()
    os.fsync(target.fileno())

os.replace(temporary, out)

print('CHECKPOINT MANIFEST READY:', out)
PYMAN

(
  cd "$PUBLISH"
  shasum -a 256 \
    "$(basename "$SNAP")" \
    bootstrap.json \
    > "SHA256SUMS-checkpoint-${DATE}.txt"
)

# Publish the descriptor last. A failed generation never advertises a
# checkpoint whose archive or checksum files are missing.
for asset in "$PUBLISH"/*; do
  [[ "$(basename "$asset")" == bootstrap.json ]] && continue
  mv "$asset" "$OUT/"
done
mv "$PUBLISH/bootstrap.json" "$OUT/bootstrap.json"

echo 'REVIEW REQUIRED: publish release assets and deploy bootstrap.json separately.'
