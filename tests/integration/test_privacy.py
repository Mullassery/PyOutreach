"""PyOutreach against the real PyConsent and PyDSR packages.

Needs PYOUTREACH_TEST_DATABASE_URL, and pyconsent and pydsr installed.
"""

import json
import random
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
import uuid
from datetime import datetime, timezone
from pathlib import Path

import pyconsent
import pydsr
from pyconsent.ledger import ConsentLedger

sys.path.insert(0, str(Path(__file__).parents[1] / "python"))
from test_pyoutreach import KEY, TENANT, Server, World, two_step  # noqa: E402

from pyoutreach import Client  # noqa: E402

PURPOSES = ["marketing_email", "analytics", "personalization", "advertising", "sale_sharing", "marketing_calls"]


def record(subject, revision, purposes, **more):
    return {
        "schema": "consent.v1", "consent_id": "c1", "subject_id": subject, "source": "cmp", "policy_version": "1",
        "consent_revision": revision, "status": "active", "purposes": purposes,
        "collected_at": "2026-01-01T00:00:00Z", "effective_at": "2026-01-01T00:00:00Z", **more,
    }


def event(subject, revision, kind, **more):
    return {
        "schema": "consent-event.v1", "event_id": str(uuid.uuid4()), "event_type": kind, "consent_id": "c1",
        "subject_id": subject, "consent_revision": revision, "policy_version": "1",
        "effective_at": f"2026-02-{revision:02}T00:00:00Z", "source": "cmp", **more,
    }


class Privacy(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = Server(World())
        cls.url = f"http://127.0.0.1:{cls.server.port}"
        cls.client = Client(cls.url, KEY)
        cls.client.save_template("hi", "sms", "Hi")
        cls.client.save_template("bye", "email", "Bye", subject="Bye")

    @classmethod
    def tearDownClass(cls):
        cls.server.kill()

    def consent(self, body, secret=b"consent-test-secret"):
        raw = json.dumps(body).encode()
        request = urllib.request.Request(
            f"{self.url}/v1/webhooks/pyconsent?tenant_id={TENANT}", data=raw, method="POST",
            headers={"Consent-Signature": pyconsent.sign(secret, raw)},
        )
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read())

    def dsr(self, kind, subject, identifiers, secret="dsr-test-secret", **more):
        request = pydsr.DataSubjectRequest(
            request_type=kind, subject_id=subject, systems=["PyOutreach"], identifiers=identifiers,
            received_at=datetime.now(timezone.utc), **more)
        request.verify(True)
        connector = pydsr.HttpConnector(f"{self.url}/v1/dsr/tasks?tenant_id={TENANT}", secret)
        log = pydsr.EvidenceLog(str(Path(tempfile.mkdtemp()) / "evidence.jsonl"))
        report = pydsr.Orchestrator({"PyOutreach": connector}, log).run(request)
        self.assertEqual(log.verify(), (True, None))
        return report, report.results["PyOutreach"]

    def test_the_ledger_agrees_with_pyconsent(self):
        """Random histories, with repeats, gaps and late events, must leave
        both with the same record and the same answer."""
        seed = random.randrange(10**9)
        rng = random.Random(seed)
        statuses = set()
        for n in range(60):
            subject = f"sub-{seed}-{n}"
            ledger, sent = ConsentLedger(), []
            for _ in range(12):
                revision = rng.randint(1, 9)
                choice = lambda: {p: rng.choice(["granted", "denied", "not_collected"]) for p in rng.sample(PURPOSES, 2)}  # noqa: E731
                kind = rng.choice(["created", "reconciled", "updated", "updated", "withdrawn", "expired", "again"])
                if kind == "again" and sent:
                    e = rng.choice(sent)
                elif kind in ("created", "reconciled", "again"):
                    kind = "created" if kind == "again" else kind
                    e = event(subject, revision, f"consent.{kind}", record=record(subject, revision, choice()))
                elif kind == "updated":
                    changes = {"purposes": choice(), "vendors": {"google": rng.choice(["granted", "denied"])}}
                    e = event(subject, revision, "consent.updated", changes=changes)
                elif kind == "withdrawn":
                    e = event(subject, revision, "consent.withdrawn", purposes=rng.choice([[], PURPOSES[:1], PURPOSES]))
                else:
                    e = event(subject, revision, "consent.expired")
                sent.append(e)
                theirs = ledger.apply(pyconsent.parse_event(e))
                status, ours = self.consent(e)
                where = f"seed {seed}, {subject}, {e}"
                self.assertEqual(status, 200, f"{where}: {ours}")
                statuses.add(theirs.status)
                self.assertEqual(
                    (ours["status"], ours["revision"], ours["needs_reconciliation"]),
                    (theirs.status, theirs.revision, ledger.needs_reconciliation(subject)), where)
            held = self.client.privacy(subject)
            mine, real = held["consent"][0]["record"], ledger.record(subject)
            self.assertEqual(mine and pyconsent.parse_record(mine), real, f"seed {seed}, {subject}")
            decision = pyconsent.evaluate(
                real, purpose="marketing_email", latest_known_revision=ledger.latest_revision(subject))
            self.assertEqual(held["marketing"]["email"] == "allowed", decision.permits, f"{held} {decision}")
        self.assertEqual(statuses, {"applied", "duplicate", "stale", "gap", "no_base"})

    def test_consent_events_must_be_signed(self):
        e = event("s", 1, "consent.created", record=record("s", 1, {"marketing_email": "granted"}))
        self.assertEqual(self.consent(e, b"wrong")[0], 401)
        self.assertEqual(self.consent({**e, "surprise": 1})[0], 422)

    def test_pydsr_requests(self):
        journey = self.client.create_journey(f"dsr {uuid.uuid4()}", two_step("dsr.event"))
        self.client.publish(journey["id"])
        customer, subject = str(uuid.uuid4()), f"sub-{uuid.uuid4()}"
        self.client.set_consent(customer, record(subject, 1, {"marketing_email": "granted"}))
        self.client.send_event("dsr.event", customer, {"note": "mine"})
        for _ in range(100):
            runs = self.client.executions(customer_id=customer)
            if runs and runs[0]["status"] == "completed":
                break
            time.sleep(0.1)

        # Found through the consent subject, with no PyOutreach id given.
        report, result = self.dsr("access", subject, {})
        self.assertEqual(result.outcome, "done", result)
        data = report.exports["PyOutreach"]
        self.assertEqual(data["events"][0]["data"], {"note": "mine"})
        self.assertEqual(len(data["messages"]), 2)
        self.assertEqual(len(data["consent_records"]), 1)

        _, result = self.dsr("objection", subject, {"profile_id": customer})
        self.assertEqual((result.outcome, result.detail), ("done", "objection:direct_marketing"))
        self.assertEqual(self.client.privacy(customer)["restrictions"], ["direct_marketing"])
        _, result = self.dsr("restriction", subject, {})
        self.assertEqual((result.outcome, result.detail), ("done", "restriction:all"))

        # An email address alone cannot find anyone here. Saying "not found"
        # would close the request with the data still held.
        _, result = self.dsr("erasure", "stranger", {"email": "a@example.com"})
        self.assertEqual((result.outcome, result.detail), ("failed", "needs_profile_id"))

        report, result = self.dsr("erasure", subject, {"profile_id": customer, "email": "a@example.com"})
        self.assertEqual((report.status, result.outcome), ("completed", "done"))
        self.assertEqual(self.client.executions(customer_id=customer), [])
        self.assertEqual(self.client.send_event("dsr.event", customer)["status"], "erased")
        _, result = self.dsr("access", subject, {"profile_id": customer})
        self.assertEqual(result.outcome, "not_found")
        _, result = self.dsr("erasure", subject, {"profile_id": customer})
        self.assertEqual(result.outcome, "not_found", "repeating it is harmless")

        _, result = self.dsr("access", subject, {"profile_id": customer}, secret="wrong")
        self.assertEqual((result.outcome, result.detail), ("failed", "http_401"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
