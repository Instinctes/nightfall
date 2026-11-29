import unittest

from network_health import (
    CAP,
    GENESIS,
    normalize,
    flags,
    report,
    pool_summary,
    replay,
    decode
)


def fixture(**changes):
    data = dict(
        network='mainnet',
        ticker='NIGHT',
        genesis=GENESIS,
        protocol_version=8,
        wire_version=6,
        tip_height=601684,
        tip_time=1795977065,
        difficulty=399679,
        peers=127,
        reachable_nodes=4,
        minted=361011000000000,
        burned_fees=3018800000,
        circulating=361007981200000,
        max_supply=CAP,
        loading=False,
        supply_invariant_ok=True,
        tip='a' * 64,
        peer_versions={'nightfalld/1.1.6': 4}
    )

    data.update(changes)

    return data


class HealthTests(unittest.TestCase):

    def test_public_shape(self):
        s = normalize(fixture())

        self.assertEqual(
            flags(s, s['tip_time']),
            []
        )

    def test_bad_inputs(self):
        cases = (
            {'genesis': 'bad'},
            {'protocol_version': 9},
            {'peers': True},
            {'tip': 'x'},
            {'minted': -1},
            {'wire_version': 6.0}
        )

        for change in cases:
            with self.subTest(change=change):
                with self.assertRaises(ValueError):
                    normalize(fixture(**change))

        with self.assertRaises(ValueError):
            decode(b'{"a":1,"a":2}')

    def test_supply(self):
        s = normalize(fixture(
            circulating=1,
            supply_invariant_ok=False
        ))

        self.assertIn(
            'Reported supply arithmetic mismatch',
            flags(s, s['tip_time'])
        )

        self.assertIn(
            'Source reports failed supply invariant',
            flags(s, s['tip_time'])
        )

    def test_clock(self):
        s = normalize(fixture())

        self.assertTrue(
            flags(s, s['tip_time'] + 181)
        )

        self.assertTrue(
            flags(s, s['tip_time'] - 121)
        )

    def test_privacy(self):
        s = normalize(fixture(
            wallet='secret',
            peer_versions={'192.0.2.1': 2}
        ))

        self.assertNotIn('wallet', s)

        self.assertEqual(
            s['peer_versions'],
            {'other': 2}
        )

    def test_rollback(self):
        a = normalize(fixture())

        b = normalize(fixture(
            tip_height=a['tip_height'] - 1
        ))

        r = report([
            (a['tip_time'], a),
            (a['tip_time'] + 15, b),
            (a['tip_time'] + 30, a)
        ], 0)

        self.assertTrue(any(
            'rollback' in w
            for w in r['warnings']
        ))

        self.assertIsNone(
            r['reported_tip_interval_seconds']
        )

    def test_interval(self):
        a = normalize(fixture())

        b = normalize(fixture(
            tip_height=a['tip_height'] + 2,
            tip_time=a['tip_time'] + 30,
            tip='b' * 64
        ))

        r = report([
            (a['tip_time'], a),
            (b['tip_time'], b)
        ], 0)

        self.assertEqual(
            r['reported_tip_interval_seconds'],
            15
        )

        self.assertEqual(
            r['pool_concentration']['status'],
            'UNKNOWN'
        )

    def test_pool(self):
        d = {
            'start_height': 901,
            'end_height': 1000,
            'pools': {'PoolA': 34}
        }

        self.assertEqual(
            pool_summary(d, 1000)['status'],
            'WARNING'
        )

        d['pools']['PoolA'] = 51

        self.assertEqual(
            pool_summary(d, 1000)['status'],
            'CRITICAL'
        )

        d['pools']['PoolA'] = 1

        self.assertEqual(
            pool_summary(d, 1000)['status'],
            'INCONCLUSIVE'
        )

        d['pools']['PoolA'] = 101

        with self.assertRaises(ValueError):
            pool_summary(d, 1000)

    def test_unavailable_sample(self):
        a = normalize(fixture())

        self.assertEqual(
            report(
                [(a['tip_time'], a)], 1
            )['status'],
            'CAUTION'
        )



    def test_evidence_replay(self):
        a = normalize(fixture())

        b = normalize(fixture(
            tip_height=a['tip_height'] + 1,
            tip_time=a['tip_time'] + 15,
            tip='b' * 64
        ))

        original = report([
            (a['tip_time'], a),
            (b['tip_time'], b)
        ], 0)

        self.assertEqual(
            len(original['observations']),
            2
        )

        self.assertEqual(
            replay(original),
            original
        )

        self.assertTrue(
            original['status_reasons']
        )

    def test_tampered_result(self):
        a = normalize(fixture())

        original = report([
            (a['tip_time'], a)
        ], 0)

        original['status'] = 'NO_OBSERVED_WARNING'

        with self.assertRaises(ValueError):
            replay(original)

    def test_invalid_evidence(self):
        a = normalize(fixture())

        original = report([
            (a['tip_time'], a)
        ], 0)

        original['observations'][0][
            'snapshot'
        ]['peers'] = True

        with self.assertRaises(ValueError):
            replay(original)


if __name__ == '__main__':
    unittest.main(verbosity=2)
