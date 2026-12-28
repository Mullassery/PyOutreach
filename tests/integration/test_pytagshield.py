"""The real PyTagShield server delivering into PyOutreach.

Runs two PyTagShield servers with webhook destinations pointed at
PyOutreach's /v1/sources/pytagshield: one with PyTagShield's default
pseudonymized ids (visitors, analytics only), one with plain customer ids
(events that reach journeys). Needs PYOUTREACH_TEST_DATABASE_URL (an empty
database), psql on PATH, and PYTAGSHIELD_BIN: the pytagshield-server command
(`cargo build -p pytagshield-server` in PyTagShield).
"""

import hashlib
import hmac
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parents[1] / "python"))
from test_pyoutreach import KEY, TENANT, Server, World, free_port  # noqa: E402

from pyoutreach import Client  # noqa: E402

DATABASE = os.environ["PYOUTREACH_TEST_DATABASE_URL"]
INGEST_TOKEN = "tag-ingest-token"


def sql(statement):
    return subprocess.run(["psql", "-XtA", "-v", "ON_ERROR_STOP=1", DATABASE, "-c", statement],
                          check=True, capture_output=True, text=True).stdout.strip()


def eventually(check, what, seconds=30):
    deadline = time.time() + seconds
    while time.time() < deadline:
        found = check()
        if found:
            return found
        time.sleep(0.1)
    raise AssertionError(f"never happened: {what}")


def post(url, body, token=INGEST_TOKEN):
    request = urllib.request.Request(url, json.dumps(body).encode(), method="POST", headers={
        "content-type": "application/json", "authorization": f"Bearer {token}"})
    try:
        with urllib.request.urlopen(request, timeout=10) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"null")


class Shield:
    """One pytagshield-server, delivering every event to PyOutreach."""

    def __init__(self, outreach_url, identity, pseudonymize):
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        minimization = ('  pseudonymize_salt: "tag-test-salt"\n' if pseudonymize
                        else "  pseudonymize_ids: false\n")
        config = f"""
server:
  listen: "127.0.0.1:{self.port}"
ingest:
  token: "{INGEST_TOKEN}"
consent:
  purposes: [analytics]
  default_policy: deny
minimization:
{minimization}  allowlist_properties: [customer_id, plan, url, revenue, currency]
destinations:
  - name: outreach
    type: webhook
    purpose: analytics
    webhook:
      url: "{outreach_url}/v1/sources/pytagshield?identity={identity}"
      headers:
        authorization: "Bearer {KEY}"
routes:
  - name: everything
    destinations: [outreach]
"""
        self.config = tempfile.NamedTemporaryFile("w", suffix=".yaml", delete=False)
        self.config.write(config)
        self.config.close()
        self.process = subprocess.Popen([os.environ["PYTAGSHIELD_BIN"], self.config.name],
                                        env={**os.environ, "RUST_LOG": "error"})
        eventually(self.up, "PyTagShield starts")

    def up(self):
        try:
            with urllib.request.urlopen(self.url + "/healthz", timeout=1) as r:
                return r.status == 200
        except OSError:
            assert self.process.poll() is None, "pytagshield-server stopped at startup"
            return False

    def send(self, event):
        return post(self.url + "/api/v1/event", event)

    def kill(self):
        self.process.kill()
        self.process.wait()
        os.unlink(self.config.name)


class PyTagShieldTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.world = World()
        cls.server = Server(cls.world)
        cls.addClassCleanup(cls.server.kill)
        outreach = f"http://127.0.0.1:{cls.server.port}"
        cls.client = Client(outreach, KEY)
        cls.visitors = Shield(outreach, "visitor", pseudonymize=True)
        cls.addClassCleanup(cls.visitors.kill)
        cls.customers = Shield(outreach, "customer", pseudonymize=False)
        cls.addClassCleanup(cls.customers.kill)

    def rows(self, where):
        found = sql(f"SELECT coalesce(json_agg(r), '[]') FROM (SELECT event_name, customer_id, anonymous_id, origin, "
                    f"properties FROM analytics_events WHERE tenant_id='{TENANT}' AND {where} ORDER BY occurred_at) r")
        return json.loads(found)

    def test_visitors_are_recorded_and_linked_once_known(self):
        visitor = f"browser-{uuid.uuid4()}"
        status, _ = self.visitors.send({"event": "page_view", "distinct_id": visitor,
                                        "properties": {"url": "/pricing", "email": "ann@example.com"},
                                        "consent": {"analytics": True}})
        self.assertLess(status, 300)
        seen = eventually(lambda: self.rows("event_name='page_view'"), "the page view reaches PyOutreach")
        self.assertEqual(seen[0]["origin"], "pytagshield")
        self.assertIsNone(seen[0]["customer_id"])
        hashed = seen[0]["anonymous_id"]
        self.assertTrue(hashed.startswith("sha256:"), hashed)
        self.assertNotIn(visitor, hashed)
        self.assertEqual(seen[0]["properties"].get("url"), "/pricing")
        self.assertNotIn("email", seen[0]["properties"], "PyTagShield drops it, so PyOutreach never sees it")

        # Signing up names the customer: earlier events become theirs too.
        self.visitors.send({"event": "signup", "distinct_id": visitor, "properties": {"customer_id": "tag-ann"},
                            "consent": {"analytics": True}})
        mine = f"anonymous_id='{hashed}' AND customer_id='tag-ann'"
        linked = eventually(lambda: len(self.rows(mine)) == 2 and self.rows(mine),
                            "the visitor's events are linked to the customer")
        self.assertEqual(sorted(r["event_name"] for r in linked), ["page_view", "signup"])

        # Without consent PyTagShield sends nothing.
        self.visitors.send({"event": "page_view", "distinct_id": "browser-no", "properties": {"url": "/x"},
                            "consent": {"analytics": False}})
        time.sleep(1)
        self.assertEqual(len(self.rows("event_name='page_view'")), 1)

    def erase(self, customer):
        body = json.dumps({"schema": "dsr-task.v1", "task_id": "t", "request_id": "r", "request_type": "erasure",
                           "subject_id": customer, "identifiers": {"customer_id": customer}}).encode()
        t = int(time.time())
        mac = hmac.new(b"dsr-test-secret", f"{t}.".encode() + body, hashlib.sha256).hexdigest()
        request = urllib.request.Request(f"{self.client.url}/v1/dsr/tasks?tenant_id={TENANT}", body, method="POST",
                                         headers={"content-type": "application/json", "x-dsr-signature": f"t={t},v1={mac}"})
        with urllib.request.urlopen(request, timeout=10) as r:
            return json.loads(r.read())["outcome"]

    def test_erasure_covers_visits_under_a_scrambled_id(self):
        # The site sends the customer id, and PyTagShield scrambles it.
        def visit(who, name):
            sent = self.visitors.send({"event": name, "distinct_id": who, "properties": {}, "consent": {"analytics": True}})
            self.assertLess(sent[0], 300)

        visit("tag-cy", "cy_before")
        visit("tag-di", "di_before")
        for name in ("cy_before", "di_before"):
            eventually(lambda: self.rows(f"event_name='{name}'"), name)  # noqa: B023
        self.assertEqual(self.erase("tag-cy"), "done")
        self.assertEqual(self.rows("event_name='cy_before'"), [])
        visit("tag-cy", "cy_after")
        visit("tag-di", "di_after")
        eventually(lambda: self.rows("event_name='di_after'"), "someone else's visits still count")
        time.sleep(1)
        self.assertEqual(self.rows("event_name='cy_after'"), [])
        self.assertEqual(len(self.rows("event_name='di_before'")), 1)

    def test_customer_events_reach_journeys(self):
        self.client.save_template("upgraded", "sms", "Thanks for upgrading to {{ event.plan }}")
        journey = self.client.create_journey("Upgraded", {
            "trigger": {"kind": "event", "event_type": "plan_upgraded"},
            "entry": "thanks",
            "nodes": [
                {"id": "thanks", "kind": "message", "channel": "sms", "template": "upgraded",
                 "purpose": "transactional", "next": "end"},
                {"id": "end", "kind": "end"},
            ],
        })
        self.client.publish(journey["id"])
        event_id = str(uuid.uuid4())
        event = {"event": "plan_upgraded", "distinct_id": "tag-bob", "event_id": event_id,
                 "properties": {"plan": "pro", "phone": "+491701234567"}, "consent": {"analytics": True}}
        self.assertLess(self.customers.send(event)[0], 300)
        sent = eventually(lambda: [d for _, d in self.world.delivered if d.get("customer_id") == "tag-bob"],
                          "the journey's message is delivered")
        self.assertEqual(sent[0]["content"]["body"], "Thanks for upgrading to pro")
        self.assertEqual(len(self.rows(f"event_id='{event_id}'")), 1)
        self.assertNotIn("phone", self.rows(f"event_id='{event_id}'")[0]["properties"])

        # PyTagShield keeps the caller's event id, so a resend starts nothing new.
        self.customers.send(event)
        time.sleep(1.5)
        self.assertEqual(len([d for _, d in self.world.delivered if d.get("customer_id") == "tag-bob"]), 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)
