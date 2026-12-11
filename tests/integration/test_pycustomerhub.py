"""PyOutreach with the real PyCustomerHub API and worker, in both directions.

Needs two empty databases, PYOUTREACH_TEST_DATABASE_URL and
PCH_TEST_DATABASE_URL, psql on PATH, and PCH_BIN_DIR: the target directory of
PyCustomerHub after `cargo build --bins --examples`.
"""

import hashlib
import hmac
import json
import os
import signal
import subprocess
import sys
import time
import unittest
import urllib.error
import urllib.request
import uuid
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parents[1] / "python"))
from test_pyoutreach import KEY, TENANT, Server, World, free_port  # noqa: E402

from pyoutreach import Client  # noqa: E402

BIN = Path(os.environ["PCH_BIN_DIR"])
HUB_DB = os.environ["PCH_TEST_DATABASE_URL"]


def sql(statement):
    return subprocess.run(["psql", "-XtA", "-v", "ON_ERROR_STOP=1", HUB_DB, "-c", statement],
                          check=True, capture_output=True, text=True).stdout.strip()


def eventually(check, what, seconds=40):
    deadline = time.time() + seconds
    while time.time() < deadline:
        found = check()
        if found:
            return found
        time.sleep(0.1)
    raise AssertionError(f"never happened: {what}")


class HubTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.broker = subprocess.Popen([BIN / "examples/mock_broker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL, text=True)
        brokers = cls.broker.stdout.readline().strip()
        cls.port = free_port()
        cls.world = World()
        cls.env = {**os.environ, "DATABASE_URL": HUB_DB, "KAFKA_BROKERS": brokers, "PORT": str(cls.port),
                   "PYCUSTOMERHUB_API_KEYS": json.dumps({"hub-key": {"tenant_id": TENANT, "role": "admin"}}),
                   "PCH_DSR_SECRET": "hub-dsr-secret", "PCH_OUTREACH_SECRET": "hub-webhook-secret", "RUST_LOG": "error"}
        cls.api = subprocess.Popen([BIN / "api"], env=cls.env, stderr=subprocess.DEVNULL)
        eventually(cls.up, "the Hub starts")

        cls.server = Server(cls.world, PYOUTREACH_HUB_URL=f"http://127.0.0.1:{cls.port}", PYOUTREACH_HUB_API_KEY="hub-key",
                            PYOUTREACH_HUB_WEBHOOK_SECRET="hub-webhook-secret")
        cls.env["PCH_OUTREACH_URL"] = f"http://127.0.0.1:{cls.server.port}"
        cls.worker = None
        cls.start_worker()
        cls.client = Client(f"http://127.0.0.1:{cls.server.port}", KEY)
        for channel in ("email", "sms"):
            cls.client.save_template(f"hi-{channel}", channel,
                                     'Hi {{ profile["core/person@1.0"].first_name | default: "there" }}', subject="Hi")
        cls.hub("POST", "/schemas", {"name": "shop", "version": "1.0", "fields": {}})

    @classmethod
    def tearDownClass(cls):
        for process in (cls.worker, cls.api, cls.server.process, cls.broker):
            process.kill()
            process.wait()

    @classmethod
    def start_worker(cls):
        cls.worker = subprocess.Popen([BIN / "worker"], env=cls.env, stdout=subprocess.DEVNULL)

    @classmethod
    def up(cls):
        try:
            return cls.hub("GET", "/healthz")[0] == 200
        except OSError:
            return False

    @classmethod
    def hub(cls, method, path, body=None, headers=None):
        raw = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(f"http://127.0.0.1:{cls.port}{path}", data=raw, method=method, headers={
            "authorization": "Bearer hub-key", "content-type": "application/json", **(headers or {})})
        try:
            with urllib.request.urlopen(request, timeout=20) as response:
                text = response.read()
                return response.status, json.loads(text) if text.startswith((b"{", b"[")) else text
        except urllib.error.HTTPError as e:
            return e.code, e.read()

    def event(self, kind, identity, data=None, person=None):
        body = {"event_id": str(uuid.uuid4()), "event_type": kind, "tenant_id": TENANT,
                "timestamp": datetime.now(timezone.utc).isoformat(), "source": {"type": "web", "name": "shop"},
                "identity": [{"namespace": n, "value": v, "source": "shop", "primary": i == 0}
                             for i, (n, v) in enumerate(identity.items())],
                "context": {"profile_updates": {"core/person@1.0": person}} if person else {},
                "data": data or {}, "schema": {"name": "shop", "version": "1.0"}}
        status, reply = self.hub("POST", "/events", body)
        self.assertEqual(status, 202, reply)
        return body["event_id"]

    def profile_of(self, event_id, seconds=40):
        return eventually(lambda: sql(f"select profile_id from events where id='{event_id}'"), "the event is stored",
                          seconds)

    def consent(self, profile, purpose, granted=True):
        status, reply = self.hub("POST", "/consent", {
            "tenant_id": TENANT, "profile_id": profile, "purpose": purpose, "granted": granted, "source": "test"})
        self.assertEqual(status, 201, reply)

    def journey(self, trigger, nodes=None, channel="sms", purpose="marketing"):
        created = self.client.create_journey(f"j {uuid.uuid4()}", {"trigger": trigger, "entry": "m", "nodes": [
            *(nodes or []),
            {"id": "m", "kind": "message", "channel": channel, "template": f"hi-{channel}", "purpose": purpose,
             "next": "end"},
            {"id": "end", "kind": "end"}]})
        self.client.publish(created["id"])
        return created["id"]

    def run_of(self, journey, profile):
        found = eventually(lambda: self.client.executions(journey_id=journey, customer_id=profile), "a run starts")
        self.assertEqual(len(found), 1)
        return found[0]["id"]

    def message(self, journey, profile, status):
        run = self.run_of(journey, profile)
        return eventually(lambda: [m for m in self.client.execution(run)["messages"] if m["status"] == status],
                          f"a message is {status}")[0]

    def decision(self, profile, action, tenant=TENANT):
        return self.hub("POST", "/consent/decisions", {"tenant_id": tenant, "profile_id": profile, "action": action})

    def test_consent_decides_and_the_profile_fills_the_template(self):
        kind = f"signup-{uuid.uuid4()}"
        receipt = self.journey({"kind": "event", "event_type": kind}, purpose="transactional")
        marketing = self.journey({"kind": "event", "event_type": kind})
        profile = self.profile_of(self.event(kind, {"customer_id": str(uuid.uuid4())}, person={"first_name": "Ann"}))
        self.message(marketing, profile, "suppressed")
        self.message(receipt, profile, "sent")
        self.assertIn("Hi Ann", [b["content"]["body"] for _, b in self.world.delivered if b["customer_id"] == profile])

        self.assertEqual(self.decision(profile, "SMS_MARKETING")[1]["reasons"][0]["kind"], "consent_missing")
        self.consent(profile, "sms")
        self.assertEqual(self.decision(profile, "SMS_MARKETING")[1], {"allowed": True, "reasons": []})
        self.assertEqual(self.decision(profile, "SMS_MARKTING")[0], 400)
        self.assertFalse(self.decision(str(uuid.uuid4()), "TRANSACTIONAL")[1]["allowed"])
        self.assertEqual(self.decision(profile, "SMS_MARKETING", str(uuid.uuid4()))[0], 403)

    def test_audience_entry_starts_a_journey_once(self):
        kind = f"viewed-{uuid.uuid4()}"
        status, audience = self.hub("POST", "/audiences", {
            "tenant_id": TENANT, "name": kind,
            "conditions": {"event": {"event_type": kind, "within_days": 7, "min_count": 2}}})
        self.assertEqual(status, 201, audience)
        journey = self.journey({"kind": "audience_entered", "audience_id": audience["id"]}, purpose="transactional")
        who = {"customer_id": str(uuid.uuid4())}
        profile = self.profile_of(self.event(kind, who))
        self.event(kind, who)
        self.event(kind, who)
        self.message(journey, profile, "sent")

    def test_merge_keeps_a_waiting_run(self):
        kind = f"cart-{uuid.uuid4()}"
        journey = self.client.create_journey(kind, {
            "trigger": {"kind": "event", "event_type": kind}, "entry": "w", "nodes": [
                {"id": "w", "kind": "wait_for_event", "timeout_seconds": 3600, "on_timeout": "end",
                 "branches": [{"event_type": kind + ".paid", "next": "paid"}]},
                {"id": "paid", "kind": "exit", "reason": "paid"}, {"id": "end", "kind": "end"}]})["id"]
        self.client.publish(journey)
        anonymous, known = str(uuid.uuid4()), str(uuid.uuid4())
        survivor = self.profile_of(self.event("seen", {"customer_id": known}))
        visitor = self.profile_of(self.event(kind, {"anonymous_id": anonymous}))
        self.assertNotEqual(visitor, survivor)
        run = self.run_of(journey, visitor)
        joined = self.profile_of(self.event("login", {"customer_id": known, "anonymous_id": anonymous}))
        self.event(kind + ".paid", {"customer_id": known})
        done = eventually(lambda: self.client.executions(journey_id=journey, customer_id=joined, status="exited"),
                          "the merged customer's event ends the wait")
        self.assertEqual(done[0]["id"], run)

    def test_erasure_reaches_pyoutreach(self):
        kind = f"order-{uuid.uuid4()}"
        journey = self.journey({"kind": "event", "event_type": kind}, purpose="transactional")
        customer = str(uuid.uuid4())
        profile = self.profile_of(self.event(kind, {"customer_id": customer}, {"secret": "gift"}))
        self.message(journey, profile, "sent")
        body = {"schema": "dsr-task.v1", "task_id": "t", "request_id": str(uuid.uuid4()), "request_type": "erasure",
                "subject_id": "s", "identifiers": {"customer_id": customer}}
        raw, now = json.dumps(body).encode(), int(time.time())
        mac = hmac.new(b"hub-dsr-secret", f"{now}.".encode() + raw, hashlib.sha256).hexdigest()
        status, reply = self.hub("POST", f"/v1/dsr/tasks?tenant_id={TENANT}", body,
                                 {"x-dsr-signature": f"t={now},v1={mac}"})
        self.assertEqual((status, reply["outcome"]), (200, "done"), reply)
        eventually(lambda: not self.client.executions(customer_id=profile), "PyOutreach forgets the customer")
        self.assertEqual(sql(f"select count(*) from outreach_outbox where profile_id='{profile}'"), "0")

    def test_nothing_is_lost_when_a_part_is_down(self):
        kind = f"outage-{uuid.uuid4()}"
        journey = self.journey({"kind": "event", "event_type": kind}, purpose="transactional")
        people = [str(uuid.uuid4()) for _ in range(12)]
        # The database refuses: these events must be read again, not skipped.
        sql("alter table events rename to events_away")
        try:
            events = [self.event(kind, {"customer_id": p}) for p in people[:6]]
            time.sleep(1.5)
            self.worker.kill()
            self.worker.wait()
            type(self).start_worker()
            time.sleep(1.5)
        finally:
            sql("alter table events_away rename to events")
        # And PyOutreach goes away and comes back.
        self.server.process.send_signal(signal.SIGSTOP)
        events += [self.event(kind, {"customer_id": p}) for p in people[6:]]
        for e in events:
            self.profile_of(e, 120)  # Kafka waits 45 seconds before it replaces a killed worker
        self.server.process.send_signal(signal.SIGCONT)
        eventually(lambda: len(self.client.executions(journey_id=journey, limit=100)) == 12, "everyone enters", 90)
        eventually(lambda: sql("select count(*) from outreach_outbox") == "0", "the queue empties", 90)
        self.assertEqual(len(self.client.executions(journey_id=journey, limit=100)), 12)

    def test_a_failed_event_is_read_again_before_the_next_one(self):
        who = {"customer_id": str(uuid.uuid4())}  # one customer, so one partition
        self.profile_of(self.event("seen", who), 120)
        sql("alter table events rename to events_away")
        try:
            failed = self.event("seen", who)
            time.sleep(1)
        finally:
            sql("alter table events_away rename to events")
        self.profile_of(self.event("seen", who))
        self.assertTrue(self.profile_of(failed, 1))

    def test_an_event_that_cannot_be_stored_does_not_block_the_rest(self):
        kind, who = f"nul-{uuid.uuid4()}", {"customer_id": str(uuid.uuid4())}
        bad = self.event(kind, who, {"note": "a\0b"})
        good = self.event(kind, who, {"note": "fine"})
        self.profile_of(good)
        self.assertIn("cannot be stored", sql(f"select reason from dead_letter_events where event_id='{bad}'"))


if __name__ == "__main__":
    unittest.main()
