"""The whole audience route, every part real:

an event -> PyCustomerHub (API and worker) -> its pyoutreach_audience_changes
view -> the pyreverseetl command -> PyOutreach -> a message, with the profile
and the consent decision read back from PyCustomerHub.

Needs what test_pycustomerhub.py needs, and PYREVERSEETL_BIN: the pyreverseetl
command.
"""

import base64
import hashlib
import hmac
import json
import os
import sys
import tempfile
import time
import unittest
import uuid
from pathlib import Path
from subprocess import run
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).parent))
import test_pycustomerhub as hub  # noqa: E402
from test_pycustomerhub import HUB_DB, KEY, TENANT, eventually, sql  # noqa: E402


class AudienceRoute(hub.HubTest):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.key = base64.urlsafe_b64encode(os.urandom(32)).decode()
        db = urlsplit(HUB_DB)
        self.etl("create-workflow", "audiences", "Audience changes", "postgres", "pyoutreach_audience_changes",
                 "--source-config", json.dumps({"host": db.hostname, "port": db.port or 5432, "database": db.path[1:],
                                                "username": db.username, "password": db.password or ""}))
        self.point_at(self.client.url)

    def etl(self, *args):
        env = {**os.environ, "PYREVERSEETL_STATE_PATH": f"{self.dir}/state.json", "PYREVERSEETL_STATE_KEY": self.key}
        out = run([os.environ["PYREVERSEETL_BIN"], *args], env=env, capture_output=True, text=True)
        self.assertIn("{", out.stdout, out.stderr)
        return json.loads(out.stdout[out.stdout.index("{"):])

    def point_at(self, address):
        self.etl("create-activation", "to_pyoutreach", "audiences", "webhook", "--dest-config", json.dumps({
            "url": f"{address}/v1/sources/pyreverseetl/audience-changes", "auth": {"type": "bearer", "token": KEY}}))

    def sync(self):
        return self.etl("execute", "to_pyoutreach", "--idempotency-store", f"{self.dir}/sent.db",
                        "--dlq-store", f"{self.dir}/dlq.db")

    def audience_of(self, kind):
        status, audience = self.hub("POST", "/audiences", {
            "tenant_id": TENANT, "name": kind,
            "conditions": {"event": {"event_type": kind, "within_days": 7, "min_count": 1}}})
        self.assertEqual(status, 201, audience)
        return audience["id"]

    def changes(self, audience, count):
        rows = f"select count(*) from pyoutreach_audience_changes where audience_id='{audience}'"
        eventually(lambda: sql(rows) == str(count), f"PyCustomerHub records {count} changes")

    def members(self, audience):
        return next((a["members"] for a in self.client.audiences() if a["audience_id"] == audience), 0)

    def test_an_event_becomes_a_personal_message(self):
        kind = f"viewed-{uuid.uuid4()}"
        audience = self.audience_of(kind)
        journey = self.journey({"kind": "audience_entered", "audience_id": audience})
        who = {"customer_id": str(uuid.uuid4())}
        profile = self.profile_of(self.event(kind, who, person={"first_name": "Ann"}))
        self.consent(profile, "sms")
        self.event(kind, who)
        self.changes(audience, 1)
        self.sync()
        self.sync()
        self.message(journey, profile, "sent")
        self.assertEqual(["Hi Ann"], [b["content"]["body"] for _, b in self.world.delivered
                                      if b["customer_id"] == profile])

    def test_without_consent_nothing_is_sent(self):
        kind = f"viewed-{uuid.uuid4()}"
        audience = self.audience_of(kind)
        journey = self.journey({"kind": "audience_entered", "audience_id": audience})
        profile = self.profile_of(self.event(kind, {"customer_id": str(uuid.uuid4())}))
        self.changes(audience, 1)
        self.sync()
        self.message(journey, profile, "suppressed")

    def test_changes_made_while_pyoutreach_is_away_arrive_later(self):
        kind = f"viewed-{uuid.uuid4()}"
        audience = self.audience_of(kind)
        journey = self.journey({"kind": "audience_entered", "audience_id": audience}, purpose="transactional")
        profile = self.profile_of(self.event(kind, {"customer_id": str(uuid.uuid4())}))
        self.changes(audience, 1)
        self.point_at(f"http://127.0.0.1:{hub.free_port()}")
        self.assertEqual(self.sync()["rows_synced"], 0)
        self.point_at(self.client.url)
        self.sync()
        self.message(journey, profile, "sent")

    def test_a_visitor_who_logs_in_is_one_person_until_erased(self):
        kind = f"viewed-{uuid.uuid4()}"
        audience = self.audience_of(kind)
        journey = self.journey({"kind": "audience_entered", "audience_id": audience}, purpose="transactional")
        browser, customer = str(uuid.uuid4()), str(uuid.uuid4())
        self.profile_of(self.event("seen", {"customer_id": customer}))
        visitor = self.profile_of(self.event(kind, {"anonymous_id": browser}))
        self.changes(audience, 1)
        self.sync()
        self.message(journey, visitor, "sent")

        person = self.profile_of(self.event("login", {"customer_id": customer, "anonymous_id": browser}))
        self.changes(audience, 3)  # the visitor leaves and the customer enters
        eventually(lambda: self.client.executions(journey_id=journey, customer_id=person), "the merge arrives")
        self.sync()
        self.assertEqual(self.members(audience), 1)
        self.assertEqual(len(self.client.executions(journey_id=journey)), 1)

        task = {"schema": "dsr-task.v1", "task_id": "t", "request_id": str(uuid.uuid4()), "request_type": "erasure",
                "subject_id": "s", "identifiers": {"customer_id": customer}}
        raw, now = json.dumps(task).encode(), int(time.time())
        mac = hmac.new(b"hub-dsr-secret", f"{now}.".encode() + raw, hashlib.sha256).hexdigest()
        status, reply = self.hub("POST", f"/v1/dsr/tasks?tenant_id={TENANT}", task,
                                 {"x-dsr-signature": f"t={now},v1={mac}"})
        self.assertEqual((status, reply["outcome"]), (200, "done"), reply)
        eventually(lambda: not self.client.executions(journey_id=journey), "PyOutreach forgets the customer")
        # Everything there is, sent again from the start, does not bring them back.
        os.remove(f"{self.dir}/sent.db")
        self.sync()
        self.changes(audience, 0)
        self.assertEqual((self.members(audience), self.client.executions(journey_id=journey)), (0, []))


# Its tests run in their own file.
for name in [n for n in dir(hub.HubTest) if n.startswith("test_")]:
    setattr(AudienceRoute, name, None)


def load_tests(loader, *_):
    return loader.loadTestsFromTestCase(AudienceRoute)


if __name__ == "__main__":
    unittest.main(verbosity=2)
