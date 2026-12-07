"""Rehearse with a scripted clock and worker; no host scheduling or inference."""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Barrier
import unittest

from supervisor import Supervisor


class FakeWorker:
    def __init__(self, supervisor, reservation):
        self.supervisor = supervisor
        self.reservation = reservation

    def send(self, event, clock, **kwargs):
        r = self.reservation
        return self.supervisor.report(r.attempt, r.generation, event, clock, **kwargs)


class Rehearsal(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / 'private'
        self.supervisor = Supervisor(self.path)
        self.start = datetime(2026, 11, 1, 0, tzinfo=timezone.utc)

    def at(self, hours):
        return self.start + timedelta(hours=hours)

    def run_start(self, tasks=('first', 'second'), **kwargs):
        self.supervisor.start('owner', kwargs.pop('zone', 'UTC'), self.start, tasks, **kwargs)
        return self.supervisor

    def test_no_implicit_start_or_public_ledger(self):
        with self.assertRaisesRegex(ValueError, 'explicitly started'):
            self.supervisor.tick(self.start)
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o700)
        self.assertEqual(self.supervisor.path.stat().st_mode & 0o777, 0o600)
        self.path.chmod(0o755)
        with self.assertRaisesRegex(ValueError, 'private'):
            Supervisor(self.path)

    def test_advances_only_after_trusted_completion(self):
        s = self.run_start()
        first = s.tick(self.at(1))
        self.assertEqual(first.task, 'first')
        fake = FakeWorker(s, first)
        self.assertFalse(fake.send('verified', self.at(1)))
        self.assertTrue(fake.send('started', self.at(1)))
        self.assertIsNone(s.tick(self.at(2)))
        self.assertTrue(fake.send('verified', self.at(2)))
        restarted = Supervisor(self.path)
        self.assertEqual(restarted.tick(self.at(2)).task, 'second')
        self.assertFalse(fake.send('verified', self.at(2)))

    def test_overlapping_ticks_reserve_once(self):
        self.run_start()
        barrier = Barrier(2)

        def tick(_):
            supervisor = Supervisor(self.path)
            barrier.wait(timeout=5)
            return supervisor.tick(self.at(9))

        with ThreadPoolExecutor(max_workers=2) as pool:
            reservations = [value for value in pool.map(tick, range(2)) if value]
        self.assertEqual(len(reservations), 1)
        self.assertEqual(reservations[0].audit_day, '2026-11-01')
        self.assertEqual(self.supervisor.pending_digest()['attempts_used'], 1)

    def test_surviving_worker_quota_blocks_parallel_audit_but_not_digest(self):
        s = self.run_start()
        first = s.tick(self.at(1))
        fake = FakeWorker(s, first)
        self.assertTrue(fake.send('started', self.at(1)))
        self.assertTrue(fake.send('quota_paused', self.at(1), retry_at=self.at(10)))
        self.assertIsNone(s.tick(self.at(9)))
        digest = s.pending_digest()
        self.assertEqual(digest['audit'], 'pending')
        self.assertEqual(digest['worker'], 'quota')
        self.assertEqual(digest['quota_until'], int(self.at(10).timestamp()))
        self.assertFalse(fake.send('quota_resumed', self.at(9)))
        self.assertIsNone(s.tick(self.at(10)))
        self.assertFalse(fake.send('verified', self.at(10)))
        self.assertTrue(fake.send('quota_resumed', self.at(10)))
        self.assertTrue(fake.send('verified', self.at(10)))
        self.assertEqual(s.tick(self.at(10)).audit_day, digest['day'])

    def test_crash_preserves_quota_and_requires_death_proof(self):
        s = self.run_start()
        first = s.tick(self.at(1))
        fake = FakeWorker(s, first)
        fake.send('started', self.at(1))
        fake.send('quota_paused', self.at(2), retry_at=self.at(5))
        restarted = Supervisor(self.path)
        self.assertIsNone(restarted.tick(self.at(3)))
        self.assertTrue(restarted.reconcile_dead(first.attempt, self.at(3), safe_to_retry=True))
        self.assertIsNone(restarted.tick(self.at(4)))
        retry = restarted.tick(self.at(5))
        self.assertEqual(retry.task, first.task)
        self.assertNotEqual(retry.attempt, first.attempt)
        self.assertFalse(fake.send('quota_resumed', self.at(5)))

    def test_unknown_effect_not_retried(self):
        s = self.run_start()
        first = s.tick(self.at(1))
        self.assertTrue(FakeWorker(s, first).send('started', self.at(1)))
        restarted = Supervisor(self.path)
        self.assertIsNone(restarted.tick(self.at(2)))
        self.assertTrue(restarted.reconcile_dead(first.attempt, self.at(2)))
        self.assertEqual(restarted.status(self.at(2))['tasks'], {'blocked': 1, 'pending': 1})
        self.assertEqual(restarted.tick(self.at(2)).task, 'second')

    def test_stop_fences_reserved_launch_and_stays_stopped(self):
        s = self.run_start()
        first = s.tick(self.at(1))
        with self.assertRaises(PermissionError):
            s.control('other', 'stop', self.at(1))
        self.assertEqual(s.control('owner', 'stop', self.at(1)), 'stopped')
        self.assertFalse(FakeWorker(s, first).send('started', self.at(1)))
        restarted = Supervisor(self.path)
        self.assertEqual(restarted.status(self.at(1))['worker'], 'cancel_requested')
        restarted.reconcile_dead(first.attempt, self.at(1), safe_to_retry=True)
        self.assertEqual(restarted.control('owner', 'resume', self.at(2)), 'stopped')
        self.assertIsNone(restarted.tick(self.at(10)))

    def test_stop_during_quota_survives_restart_and_deadline(self):
        s = self.run_start()
        first = s.tick(self.at(1))
        fake = FakeWorker(s, first)
        self.assertTrue(fake.send('started', self.at(1)))
        self.assertTrue(fake.send('quota_paused', self.at(2), retry_at=self.at(10)))
        self.assertEqual(s.control('owner', 'stop', self.at(3)), 'stopped')
        recovered = Supervisor(self.path)
        self.assertEqual(recovered.status(self.at(10))['worker'], 'cancel_requested')
        self.assertFalse(FakeWorker(recovered, first).send('quota_resumed', self.at(10)))
        self.assertTrue(recovered.reconcile_dead(first.attempt, self.at(10), safe_to_retry=True))
        self.assertIsNone(recovered.tick(self.at(10)))
        self.assertEqual(recovered.status(self.at(10))['attempts_used'], 1)

    def test_pause_cancels_quota_worker_and_resume_still_waits(self):
        s = self.run_start()
        first = s.tick(self.at(1))
        fake = FakeWorker(s, first)
        fake.send('started', self.at(1))
        fake.send('quota_paused', self.at(1), retry_at=self.at(6))
        s.control('owner', 'pause', self.at(2))
        self.assertEqual(s.status(self.at(2))['worker'], 'cancel_requested')
        s.control('owner', 'resume', self.at(3))
        self.assertIsNone(s.tick(self.at(3)))
        self.assertTrue(s.reconcile_dead(first.attempt, self.at(4), safe_to_retry=True))
        self.assertIsNone(s.tick(self.at(5)))
        retry = s.tick(self.at(6))
        self.assertGreater(retry.generation, first.generation)
        self.assertFalse(fake.send('quota_resumed', self.at(6)))

    def test_expiry_fences_hung_worker_even_during_quota(self):
        s = self.run_start()
        fake = FakeWorker(s, s.tick(self.at(1)))
        fake.send('started', self.at(1))
        fake.send('quota_paused', self.at(1), retry_at=self.at(200))
        self.assertIsNone(s.tick(self.at(168)))
        self.assertEqual(s.status(self.at(168))['run'], 'expired')
        self.assertEqual(s.status(self.at(168))['worker'], 'cancel_requested')
        self.assertFalse(fake.send('quota_resumed', self.at(200)))
        self.assertIsNone(s.tick(self.at(4)))

    def test_attempt_budget_reserves_audit_capacity(self):
        s = self.run_start(budget=2, audit_reserve=1)
        fake = FakeWorker(s, s.tick(self.at(1)))
        fake.send('started', self.at(1))
        fake.send('verified', self.at(1))
        self.assertIsNone(s.tick(self.at(2)))
        audit = FakeWorker(s, s.tick(self.at(8)))
        self.assertIsNotNone(audit.reservation.audit_day)
        audit.send('started', self.at(8))
        audit.send('partial', self.at(8))
        self.assertIsNone(s.tick(self.at(32)))
        self.assertEqual(s.status(self.at(32))['attempts_used'], 2)

    def test_repeated_local_hour_creates_one_audit_and_digest(self):
        s = self.run_start(tasks=(), zone='America/New_York', audit_hour=1, digest_hour=1)
        # 05:00 and 06:00 UTC are both 01:00 local, on opposite sides of DST fold.
        first = s.tick(self.at(5))
        # Start was still October 31 in this zone; that review date is missed.
        self.assertEqual(first.audit_day, '2026-11-01')
        fake = FakeWorker(s, first)
        fake.send('started', self.at(5))
        fake.send('partial', self.at(5))
        original = s.pending_digest()
        self.assertIsNone(s.tick(self.at(6)))
        self.assertEqual(s.pending_digest(), original)
        s.ack_digest(original['day'])
        self.assertIsNone(s.pending_digest())
        self.assertEqual(s.status(self.at(6))['audit'], 'partial')

    def test_downtime_bounded_catchup_and_outbox_retry(self):
        s = self.run_start(tasks=())
        first = s.tick(self.at(9))
        fake = FakeWorker(s, first)
        fake.send('started', self.at(9))
        fake.send('partial', self.at(9))
        next_audit = s.tick(self.at(81))
        self.assertEqual(next_audit.audit_day, '2026-11-04')
        self.assertEqual(next_audit.lag_days, ('2026-11-01', '2026-11-02'))
        digest = s.pending_digest()
        self.assertEqual([row['state'] for row in digest['lag']], ['partial', 'missed', 'missed'])
        recovered = Supervisor(self.path)
        self.assertEqual(recovered.pending_digest(), digest)
        self.assertIsNone(recovered.tick(self.at(81)))
        fake = FakeWorker(recovered, next_audit)
        fake.send('started', self.at(81))
        with self.assertRaisesRegex(ValueError, 'outside'):
            fake.send('verified', self.at(81), covered_lag=('2026-11-03',))
        with self.assertRaisesRegex(ValueError, 'blocked'):
            fake.send('blocked', self.at(81), covered_lag=('2026-11-02',))
        self.assertTrue(fake.send('verified', self.at(81), covered_lag=iter(('2026-11-02',))))
        self.assertEqual([row['audit_day'] for row in recovered.status(self.at(81))['lag']],
                         ['2026-11-01', '2026-11-03'])
        recovered.ack_digest(digest['day'])
        self.assertIsNone(recovered.pending_digest())


if __name__ == '__main__':
    unittest.main()
