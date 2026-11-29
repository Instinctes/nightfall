#!/usr/bin/env python3
import argparse
import html
import json
import re
import sys
import time
import urllib.request
from pathlib import Path

URL = 'https://nightfallcoin.org/network.json'

GENESIS = (
    '061a052d49607ff8f4b306c75d622ebd'
    '230cff4ec3a45a6dffc2f7738d4b20de'
)

CAP = 90_000_000
UNIT = 100_000_000
LIMIT = 128 * 1024


def require(ok, message):
    if not ok:
        raise ValueError(message)


def integer(value, name, maximum=2**64 - 1):
    require(
        type(value) is int
        and 0 <= value <= maximum,
        'invalid ' + name
    )
    return value


def unique(pairs):
    out = {}
    for key, value in pairs:
        require(key not in out, 'duplicate JSON key')
        out[key] = value
    return out


def decode(raw):
    require(len(raw) <= LIMIT, 'response too large')
    return json.loads(
        raw.decode('utf-8'),
        object_pairs_hook=unique
    )


def normalize(d):
    require(type(d) is dict, 'expected object')

    require(
        d.get('network') == 'mainnet'
        and d.get('ticker') == 'NIGHT',
        'wrong network'
    )

    require(d.get('genesis') == GENESIS, 'wrong genesis')

    require(
        type(d.get('protocol_version')) is int
        and d['protocol_version'] == 8
        and type(d.get('wire_version')) is int
        and d['wire_version'] == 6,
        'unsupported protocol'
    )

    result = {}

    for key in (
        'tip_height',
        'tip_time',
        'difficulty',
        'peers',
        'reachable_nodes',
        'minted',
        'burned_fees',
        'circulating',
        'max_supply'
    ):
        result[key] = integer(d.get(key), key)

    for key in ('loading', 'supply_invariant_ok'):
        require(
            type(d.get(key)) is bool,
            'invalid ' + key
        )
        result[key] = d[key]

    tip = d.get('tip')

    require(
        isinstance(tip, str)
        and re.fullmatch('[0-9a-f]{64}', tip),
        'invalid tip'
    )

    result['tip'] = tip

    versions = d.get('peer_versions', {})

    require(
        type(versions) is dict
        and len(versions) <= 256,
        'invalid peer_versions'
    )

    clean = {}

    for key, count in versions.items():
        count = integer(
            count,
            'version count',
            1_000_000
        )

        pattern = (
            r'nightfalld/[0-9]{1,6}'
            r'\.[0-9]{1,6}\.[0-9]{1,6}'
        )

        label = (
            key if re.fullmatch(pattern, key)
            else 'other'
        )

        clean[label] = clean.get(label, 0) + count

    result['peer_versions'] = dict(sorted(clean.items()))

    return result


def flags(s, observed):
    out = []

    if s['loading']:
        out.append('Source reports loading')

    if (
        s['max_supply'] != CAP
        or not 0 <= s['circulating']
        <= s['minted'] <= CAP * UNIT
    ):
        out.append('Reported supply outside expected bounds')

    if s['minted'] - s['burned_fees'] != s['circulating']:
        out.append('Reported supply arithmetic mismatch')

    if not s['supply_invariant_ok']:
        out.append('Source reports failed supply invariant')

    if observed - s['tip_time'] > 180:
        out.append('Reported tip older than 180 seconds')

    if s['tip_time'] - observed > 120:
        out.append(
            'Reported tip ahead of observer clock '
            'by over 120 seconds'
        )

    if s['peers'] == 0:
        out.append('Source reports zero peers')

    if s['difficulty'] == 0:
        out.append('Source reports zero difficulty')

    return out


def pool_summary(d, height):
    if d is None:
        return {
            'status': 'UNKNOWN',
            'reason': (
                'No verified aggregate pool feed configured'
            )
        }

    require(
        type(d) is dict
        and set(d) == {
            'start_height',
            'end_height',
            'pools'
        },
        'invalid pool schema'
    )

    start = integer(d['start_height'], 'start_height')
    end = integer(d['end_height'], 'end_height')

    require(
        start <= end <= height
        and end - start < 100_000
        and height - end <= 120,
        'invalid or stale pool window'
    )

    pools = d['pools']

    require(
        type(pools) is dict
        and len(pools) <= 256,
        'invalid pools'
    )

    total = end - start + 1

    for name, count in pools.items():
        require(
            re.fullmatch(
                r'[A-Za-z][A-Za-z0-9_-]{0,31}',
                name
            ),
            'invalid pool label'
        )

        integer(count, 'pool count', total)

    known = sum(pools.values())

    require(
        known <= total,
        'pool counts exceed window'
    )

    largest = max(pools.values(), default=0)

    if largest * 2 >= total:
        status = 'CRITICAL'
    elif largest * 3 >= total:
        status = 'WARNING'
    elif total - known + largest >= (total + 2) // 3:
        status = 'INCONCLUSIVE'
    else:
        status = 'NO_KNOWN_THRESHOLD_BREACH'

    return {
        'status': status,
        'start_height': start,
        'end_height': end,
        'total_blocks': total,
        'unattributed_blocks': total - known,
        'largest_reported_share_pct': round(
            100 * largest / total, 2
        ),
        'known_pool_coverage_pct': round(
            100 * known / total, 2
        ),
        'reported_pool_blocks': dict(
            sorted(pools.items())
        ),
        'basis': (
            'Unverified supplied block attribution; '
            'not measured hashrate'
        )
    }


def report(samples, failures, pools=None):
    require(bool(samples), 'no valid samples')

    now, last = samples[-1]

    warnings = list(dict.fromkeys(
        warning
        for observed, sample in samples
        for warning in flags(sample, observed)
    ))

    interval = None

    if len(samples) >= 2:
        prev_time, prev = samples[0]

        rollback = any(
            b['tip_height'] < a['tip_height']
            or (
                b['tip_height'] == a['tip_height']
                and b['tip'] != a['tip']
            )
            for (_, a), (_, b)
            in zip(samples, samples[1:])
        )

        if rollback:
            warnings.append(
                'Reported tip rollback or replacement; '
                'not a confirmed reorg'
            )

        elif (
            last['tip_height'] == prev['tip_height']
            and now - prev_time >= 60
        ):
            warnings.append(
                'No reported height advance during observation'
            )

        elif (
            not warnings
            and last['tip_height'] > prev['tip_height']
            and last['tip_time'] > prev['tip_time']
        ):
            interval = round(
                (last['tip_time'] - prev['tip_time'])
                / (last['tip_height'] - prev['tip_height']),
                2
            )

    if failures:
        warnings.append(
            'One or more samples unavailable or invalid'
        )

    try:
        pool = pool_summary(pools, last['tip_height'])
    except ValueError:
        pool = {
            'status': 'UNKNOWN',
            'reason': 'Invalid or stale pool aggregate'
        }

    return {
        'schema': 1,
        'source': URL,
        'observed_at': now,
        'sample_count': len(samples),
        'observations': [
            {
                'observed_at': observed,
                'snapshot': sample
            }
            for observed, sample in samples
        ],
        'status_reasons': (
            warnings + (
                ['Pool assessment: ' + pool['status']]
                if pool['status']
                != 'NO_KNOWN_THRESHOLD_BREACH'
                else []
            )
        ),
        'failed_samples': failures,
        'status': (
            'CAUTION'
            if warnings
            or pool['status'] != 'NO_KNOWN_THRESHOLD_BREACH'
            else 'NO_OBSERVED_WARNING'
        ),
        'warnings': warnings,
        'snapshot': last,
        'reported_tip_interval_seconds': interval,
        'pool_concentration': pool,
        'trust': (
            'Single-source claims; no independent '
            'chain or operator verification'
        )
    }



def canonical(value):
    return json.dumps(
        value,
        sort_keys=True,
        separators=(',', ':'),
        ensure_ascii=True
    )


def replay(evidence):
    require(type(evidence) is dict, 'invalid evidence')

    require(
        type(evidence.get('schema')) is int
        and evidence['schema'] == 1,
        'unsupported evidence schema'
    )

    require(
        evidence.get('source') == URL,
        'unexpected evidence source'
    )

    require(
        evidence.get('pool_concentration')
        == pool_summary(None, 0),
        'replay requires report without pool input'
    )

    observations = evidence.get('observations')

    require(
        type(observations) is list
        and 1 <= len(observations) <= 12,
        'invalid observation count'
    )

    failures = integer(
        evidence.get('failed_samples'),
        'failed_samples',
        12
    )

    require(
        len(observations) + failures <= 12,
        'too many samples'
    )

    samples = []

    for entry in observations:
        require(
            type(entry) is dict
            and set(entry) == {
                'observed_at', 'snapshot'
            },
            'invalid observation'
        )

        observed = integer(
            entry['observed_at'],
            'observed_at'
        )

        snapshot = entry['snapshot']

        require(
            type(snapshot) is dict,
            'invalid snapshot'
        )

        raw = dict(snapshot)

        raw.update(
            network='mainnet',
            ticker='NIGHT',
            genesis=GENESIS,
            protocol_version=8,
            wire_version=6
        )

        normalized = normalize(raw)

        require(
            canonical(normalized)
            == canonical(snapshot),
            'noncanonical snapshot'
        )

        samples.append((observed, normalized))

    reconstructed = report(samples, failures)

    require(
        canonical(reconstructed)
        == canonical(evidence),
        'report does not match observations'
    )

    return reconstructed


def read_evidence(path):
    limit = 2 * 1024 * 1024

    with path.open('rb') as f:
        raw = f.read(limit + 1)

    require(
        len(raw) <= limit,
        'evidence exceeds size limit'
    )

    return json.loads(
        raw.decode('utf-8'),
        object_pairs_hook=unique
    )


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(
        self, req, fp, code, msg, headers, newurl
    ):
        return None


def fetch():
    req = urllib.request.Request(
        URL,
        headers={
            'Accept': 'application/json',
            'Cache-Control': 'no-cache',
            'User-Agent': 'NightfallHealth/0.1'
        }
    )

    opener = urllib.request.build_opener(NoRedirect())

    with opener.open(req, timeout=15) as response:
        return normalize(
            decode(response.read(LIMIT + 1))
        )


def save(path, text):
    temp = path.with_suffix(path.suffix + '.tmp')
    temp.write_text(text, encoding='utf-8')
    temp.replace(path)


def main():
    parser = argparse.ArgumentParser(
        description='Read-only public Nightfall health observations'
    )

    parser.add_argument(
        '--output',
        type=Path,
        required=False
    )

    parser.add_argument(
        '--samples',
        type=int,
        default=3,
        choices=range(1, 13)
    )

    parser.add_argument(
        '--interval',
        type=int,
        default=30,
        choices=range(15, 301)
    )

    parser.add_argument('--pool-file', type=Path)

    parser.add_argument('--replay', type=Path)

    args = parser.parse_args()

    if args.replay is not None:
        if args.pool_file is not None:
            parser.error('pool input is not supported in replay')

        try:
            result = replay(read_evidence(args.replay))

        except (
            OSError,
            ValueError,
            TypeError,
            UnicodeError,
            RecursionError
        ) as exc:
            print(
                'REPLAY FAILED: ' + str(exc),
                file=sys.stderr
            )
            return 3

        print('REPLAY VERIFIED')
        print('Observations:', result['sample_count'])
        print('Status:', result['status'])
        print('Internal consistency only.')
        print('Source authenticity is not established.')
        return 0

    if args.output is None:
        parser.error('--output is required in live mode')

    args.output.mkdir(
        parents=True,
        exist_ok=True
    )

    samples = []
    failed = 0

    for i in range(args.samples):
        if i:
            time.sleep(args.interval)

        try:
            s = fetch()
            samples.append((int(time.time()), s))

            print(
                'Sample %d: height %d'
                % (i + 1, s['tip_height']),
                flush=True
            )

        except (OSError, ValueError, UnicodeError) as exc:
            failed += 1

            print(
                'Sample %d unavailable (%s)'
                % (i + 1, type(exc).__name__),
                file=sys.stderr,
                flush=True
            )

    if not samples:
        r = {
            'schema': 1,
            'source': URL,
            'status': 'UNAVAILABLE',
            'failed_samples': failed,
            'observed_at': int(time.time())
        }
    else:
        pools = None

        if args.pool_file:
            try:
                with args.pool_file.open('rb') as f:
                    pools = decode(f.read(LIMIT + 1))

            except (OSError, ValueError, UnicodeError):
                pools = {}

        r = report(samples, failed, pools)

    data = json.dumps(
        r,
        indent=2,
        sort_keys=True,
        ensure_ascii=True
    ) + '\n'

    save(args.output / 'health.json', data)

    page = (
        '<!doctype html>'
        '<html lang="en">'
        '<meta charset="utf-8">'
        '<meta name="viewport" '
        'content="width=device-width,initial-scale=1">'
        '<title>Nightfall network health</title>'
        '<style>'
        'body{font:16px system-ui;max-width:850px;'
        'margin:2rem auto;padding:1rem}'
        'pre{white-space:pre-wrap;overflow-wrap:anywhere}'
        '</style>'
        '<h1>Nightfall network health</h1>'
        '<p>Reported data only. No independent validation.</p>'
        '<pre>'
        + html.escape(data)
        + '</pre></html>\n'
    )

    save(args.output / 'health.html', page)

    print(data, end='')

    return 2 if not samples else 0


if __name__ == '__main__':
    sys.exit(main())
