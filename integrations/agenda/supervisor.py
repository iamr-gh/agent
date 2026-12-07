"""Offline agenda state machine. No subprocess, network, or notification sender."""

from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
import json
import os
import sqlite3
import stat
from zoneinfo import ZoneInfo


SCHEMA = """
CREATE TABLE IF NOT EXISTS run (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    owner TEXT NOT NULL, zone TEXT NOT NULL, started INTEGER NOT NULL,
    expires INTEGER NOT NULL, budget INTEGER NOT NULL,
    audit_reserve INTEGER NOT NULL, audit_hour INTEGER NOT NULL,
    digest_hour INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'running', generation INTEGER NOT NULL DEFAULT 0,
    quota_until INTEGER, last_tick INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS job (
    id INTEGER PRIMARY KEY, task TEXT UNIQUE, audit_day TEXT UNIQUE,
    state TEXT NOT NULL DEFAULT 'pending',
    CHECK ((task IS NULL) <> (audit_day IS NULL))
);
CREATE TABLE IF NOT EXISTS attempt (
    id INTEGER PRIMARY KEY, job INTEGER NOT NULL REFERENCES job(id),
    generation INTEGER NOT NULL, state TEXT NOT NULL, lag_days TEXT NOT NULL,
    outstanding INTEGER NOT NULL DEFAULT 1
);
CREATE UNIQUE INDEX IF NOT EXISTS one_outstanding ON attempt(outstanding)
    WHERE outstanding = 1;
CREATE TABLE IF NOT EXISTS outbox (
    day TEXT PRIMARY KEY, digest TEXT NOT NULL, acked INTEGER NOT NULL DEFAULT 0
);
"""


def timestamp(clock):
    if clock.utcoffset() is None:
        raise ValueError('clock must be timezone-aware')
    return int(clock.timestamp())


@dataclass(frozen=True)
class Reservation:
    attempt: int
    generation: int
    task: str | None
    audit_day: str | None  # Local date of review, not the date of the preceding window.
    lag_days: tuple[str, ...]


class Supervisor:
    """One rehearsal charter per DB. Each method owns one writer transaction.

    An outstanding row fences both a reservation and a possibly live worker.
    Only the trusted harness may report verified results or establish worker death.
    A future launcher needs its own host lock and OS worker reconciliation; it
    cannot treat a reservation returned by tick as unconditional launch authority.
    """

    def __init__(self, directory):
        directory = Path(directory)
        directory.mkdir(mode=0o700, exist_ok=True)
        meta = directory.lstat()
        if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o077:
            raise ValueError('ledger directory must be private and owner-owned')
        self.path = directory / 'ledger.sqlite3'
        fd = os.open(self.path, os.O_WRONLY | os.O_NONBLOCK | os.O_CREAT | os.O_NOFOLLOW, 0o600)
        try:
            meta = os.fstat(fd)
            if not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o077:
                raise ValueError('ledger must be a private regular file')
        finally:
            os.close(fd)
        with self.transaction() as db:
            for stmt in SCHEMA.split(';'):
                if stmt.strip():
                    db.execute(stmt)

    @contextmanager
    def transaction(self):
        db = sqlite3.connect(self.path, timeout=5)
        db.row_factory = sqlite3.Row
        db.execute('PRAGMA foreign_keys = ON')
        try:
            with db:
                db.execute('BEGIN IMMEDIATE')
                yield db
        finally:
            db.close()

    def start(self, owner, zone, clock, tasks, *, budget=30, audit_reserve=7,
              audit_hour=8, digest_hour=9):
        ZoneInfo(zone)
        now = timestamp(clock)
        if not owner or not 0 < audit_reserve <= budget or not 0 <= audit_hour <= digest_hour < 24:
            raise ValueError('invalid rehearsal charter')
        with self.transaction() as db:
            db.execute('INSERT INTO run(singleton, owner, zone, started, expires, budget, '
                       'audit_reserve, audit_hour, digest_hour, last_tick) '
                       'VALUES (1,?,?,?,?,?,?,?,?,?)',
                       (owner, zone, now, now + 7 * 86400, budget, audit_reserve,
                        audit_hour, digest_hour, now))
            db.executemany('INSERT INTO job(task) VALUES (?)', ((task,) for task in tasks))

    @staticmethod
    def _run(db):
        row = db.execute('SELECT * FROM run').fetchone()
        if row is None:
            raise ValueError('no explicitly started rehearsal')
        return row

    @staticmethod
    def _fence(db, state):
        db.execute('UPDATE run SET state=?, generation=generation+1', (state,))
        db.execute("UPDATE attempt SET state='cancel_requested' WHERE outstanding=1")

    def _clock(self, db, clock):
        run = self._run(db)
        # Conservative on backwards wall-clock adjustments, including after a restart.
        now = max(timestamp(clock), run['last_tick'])
        db.execute('UPDATE run SET last_tick=?', (now,))
        if now >= run['expires'] and run['state'] in ('running', 'paused'):
            self._fence(db, 'expired')
            run = self._run(db)
        return now, run

    @staticmethod
    def _local(ts, run):
        return datetime.fromtimestamp(ts, timezone.utc).astimezone(ZoneInfo(run['zone']))

    def tick(self, clock):
        """Reconcile schedule and reserve at most one audit or research attempt."""
        with self.transaction() as db:
            now, run = self._clock(db, clock)
            if run['state'] not in ('running', 'paused'):
                return None
            local = self._local(now, run)
            today = local.date().isoformat()
            self._plan_audits(db, run, local)
            reservation = self._reserve(db, run, now)
            if local.hour >= run['digest_hour']:
                digest = self._digest(db, run, today, now)
                db.execute('INSERT OR IGNORE INTO outbox(day,digest) VALUES (?,?)',
                           (today, json.dumps(digest, sort_keys=True)))
            return reservation

    def _plan_audits(self, db, run, local):
        day = self._local(run['started'], run).date()
        while day < local.date():
            db.execute('INSERT OR IGNORE INTO job(audit_day,state) VALUES (?,\'missed\')',
                       (day.isoformat(),))
            day += timedelta(days=1)
        db.execute("UPDATE job SET state='missed' WHERE state='pending' AND audit_day < ?",
                   (local.date().isoformat(),))
        if local.hour >= run['audit_hour']:
            db.execute('INSERT OR IGNORE INTO job(audit_day) VALUES (?)', (day.isoformat(),))

    @staticmethod
    def _reserve(db, run, now):
        if run['state'] != 'running' or (run['quota_until'] or 0) > now:
            return None
        if db.execute('SELECT 1 FROM attempt WHERE outstanding=1').fetchone():
            return None
        used, audits = db.execute('SELECT count(*), count(job.audit_day) FROM attempt '
                                  'JOIN job ON job.id=attempt.job').fetchone()
        if used >= run['budget']:
            return None
        job = db.execute("SELECT * FROM job WHERE state='pending' "
                         'AND audit_day IS NOT NULL ORDER BY audit_day LIMIT 1').fetchone()
        if job is None and run['budget'] - used > max(0, run['audit_reserve'] - audits):
            job = db.execute("SELECT * FROM job WHERE state='pending' AND task IS NOT NULL "
                             'ORDER BY id LIMIT 1').fetchone()
        if job is None:
            return None
        lag = tuple(row[0] for row in db.execute('SELECT audit_day FROM job WHERE audit_day < ? '
                                               "AND state IN ('missed','partial') "
                                               'ORDER BY audit_day LIMIT 2', (job['audit_day'],)))
        attempt = db.execute('INSERT INTO attempt(job,generation,state,lag_days) '
                             "VALUES (?,?,'reserved',?)",
                             (job['id'], run['generation'], json.dumps(lag))).lastrowid
        db.execute("UPDATE job SET state='active' WHERE id=?", (job['id'],))
        return Reservation(attempt, run['generation'], job['task'], job['audit_day'], lag)

    @staticmethod
    def _digest(db, run, today, now):
        audit = db.execute('SELECT state FROM job WHERE audit_day=?', (today,)).fetchone()
        lag = db.execute("SELECT audit_day, state FROM job WHERE audit_day < ? "
                         "AND state <> 'verified' ORDER BY audit_day", (today,)).fetchall()
        tasks = db.execute('SELECT state, count(*) FROM job WHERE task IS NOT NULL '
                           'GROUP BY state').fetchall()
        return dict(day=today, run=run['state'], audit=audit['state'] if audit else 'not_due',
                    lag=[dict(row) for row in lag], tasks=dict(tasks),
                    quota_until=run['quota_until'] if (run['quota_until'] or 0) > now else None,
                    worker=(worker['state'] if (worker := db.execute(
                        'SELECT state FROM attempt WHERE outstanding=1').fetchone()) else None),
                    attempts_used=db.execute('SELECT count(*) FROM attempt').fetchone()[0],
                    attempt_budget=run['budget'])

    def status(self, clock):
        with self.transaction() as db:
            now, run = self._clock(db, clock)
            return self._digest(db, run, self._local(now, run).date().isoformat(), now)

    def control(self, owner, command, clock):
        with self.transaction() as db:
            if owner != self._run(db)['owner']:
                raise PermissionError('not the rehearsal owner')
            _, run = self._clock(db, clock)
            if command == 'stop' and run['state'] in ('running', 'paused'):
                self._fence(db, 'stopped')
            elif command == 'pause' and run['state'] == 'running':
                self._fence(db, 'paused')
            elif command == 'resume' and run['state'] == 'paused':
                db.execute("UPDATE run SET state='running'")
            elif command not in ('pause', 'resume', 'stop'):
                raise ValueError('unknown control')
            return self._run(db)['state']

    def report(self, attempt_id, generation, event, clock, *, retry_at=None, covered_lag=()):
        """Accept a trusted harness callback, never raw worker output."""
        with self.transaction() as db:
            now, run = self._clock(db, clock)
            attempt = db.execute('SELECT * FROM attempt WHERE id=? AND outstanding=1',
                                 (attempt_id,)).fetchone()
            if (not attempt or generation != run['generation'] or
                    generation != attempt['generation'] or run['state'] != 'running'):
                return False
            state = attempt['state']
            if event == 'started' and state == 'reserved':
                db.execute("UPDATE attempt SET state='running' WHERE id=?", (attempt_id,))
            elif event == 'quota_paused' and state in ('running', 'quota'):
                if retry_at is None or timestamp(retry_at) <= now:
                    raise ValueError('quota needs a future retry deadline')
                until = max(timestamp(retry_at), run['quota_until'] or 0)
                db.execute('UPDATE run SET quota_until=?', (until,))
                db.execute("UPDATE attempt SET state='quota' WHERE id=?", (attempt_id,))
            elif event == 'quota_resumed' and state == 'quota' and now >= run['quota_until']:
                db.execute('UPDATE run SET quota_until=NULL')
                db.execute("UPDATE attempt SET state='running' WHERE id=?", (attempt_id,))
            elif event in ('verified', 'partial', 'blocked') and state == 'running':
                # Terminal callbacks are only issued after the fake worker exits.
                covered_lag = tuple(covered_lag)
                if covered_lag and event == 'blocked':
                    raise ValueError('blocked attempts cannot verify catch-up windows')
                if not set(covered_lag).issubset(json.loads(attempt['lag_days'])):
                    raise ValueError('cannot verify windows outside this reservation')
                db.execute('UPDATE attempt SET state=?, outstanding=0 WHERE id=?', (event, attempt_id))
                db.execute('UPDATE job SET state=? WHERE id=?', (event, attempt['job']))
                db.executemany("UPDATE job SET state='verified' WHERE audit_day=?",
                               ((day,) for day in covered_lag))
            else:
                return False
            return True

    def reconcile_dead(self, attempt_id, clock, *, safe_to_retry=False):
        """Trusted death/containment proof is a caller precondition, not a lease timeout."""
        with self.transaction() as db:
            now, run = self._clock(db, clock)
            job = db.execute('SELECT job.* FROM attempt JOIN job ON job.id=attempt.job '
                             'WHERE attempt.id=? AND outstanding=1', (attempt_id,)).fetchone()
            if job is None:
                return False
            state = 'blocked'
            if safe_to_retry and run['state'] in ('running', 'paused'):
                if job['audit_day'] is None or job['audit_day'] == self._local(now, run).date().isoformat():
                    state = 'pending'
                else:
                    state = 'missed'
            db.execute("UPDATE attempt SET state='lost', outstanding=0 WHERE id=?", (attempt_id,))
            db.execute('UPDATE job SET state=? WHERE id=?', (state, job['id']))
            return True

    def pending_digest(self):
        """Newest undelivered digest; newer delivery supersedes stale notices."""
        with self.transaction() as db:
            row = db.execute('SELECT digest FROM outbox WHERE acked=0 ORDER BY day DESC LIMIT 1').fetchone()
            return json.loads(row['digest']) if row else None

    def ack_digest(self, day):
        with self.transaction() as db:
            if db.execute('SELECT 1 FROM outbox WHERE day=?', (day,)).fetchone():
                db.execute('UPDATE outbox SET acked=1 WHERE day <= ?', (day,))
