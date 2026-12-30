"""Tests the installed package: the client against the real server binary.

Needs an empty Postgres database in PYOUTREACH_TEST_DATABASE_URL, and fails
rather than skips without it.
"""

import json
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import sysconfig
import threading
import time
import unittest
import uuid
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from pyoutreach import Client, OutreachError

DATABASE = os.environ["PYOUTREACH_TEST_DATABASE_URL"]
TENANT = str(uuid.uuid4())
KEY = "python-test-admin-key"


def binary() -> str:
    """The command this interpreter's package installed, not another on PATH."""
    found = shutil.which("pyoutreach", path=sysconfig.get_path("scripts"))
    assert found, "the pyoutreach command was not installed"
    return found


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class World(ThreadingHTTPServer):
    """Stands in for PyCustomerHub and for the delivery address."""

    daemon_threads = True

    def handle_error(self, request, client_address):
        """A killed server hangs up mid-answer; that is the point."""
        if not isinstance(sys.exc_info()[1], ConnectionError):
            super().handle_error(request, client_address)

    def __init__(self):
        self.delivered = []
        self.slow = 0
        super().__init__(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server_address[1]}"
        threading.Thread(target=self.serve_forever, daemon=True).start()


class Handler(BaseHTTPRequestHandler):
    def reply(self, body):
        raw = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        self.reply({"tenant_id": TENANT, "mixins": {"core/person@1.0": {"first_name": "Ann"}}})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if self.path == "/deliver":
            self.server.delivered.append((self.headers["idempotency-key"], body))
            time.sleep(self.server.slow)
            self.reply({})
        else:
            self.reply({"allowed": True, "reasons": []})

    def log_message(self, *args):
        pass


class Server:
    def __init__(self, world, **env):
        self.env = env
        self.port = free_port()
        self.world = world
        self.process = None
        self.start()

    def start(self):
        env = {
            **os.environ,
            "DATABASE_URL": DATABASE,
            "PYOUTREACH_BIND": f"127.0.0.1:{self.port}",
            "PYOUTREACH_API_KEYS": json.dumps({KEY: {"name": "tests", "tenant_id": TENANT, "role": "admin"}}),
            "PYOUTREACH_HUB_URL": self.world.url,
            "PYOUTREACH_DELIVERY_URL": self.world.url + "/deliver",
            "PYOUTREACH_DELIVERY_DEDUPLICATES": "1",
            "PYOUTREACH_POLL_MS": "20",
            "PYOUTREACH_CLIENT_SECRET": "x" * 32,
            "PYOUTREACH_CONSENT_SECRET": "consent-test-secret",
            "PYOUTREACH_DSR_SECRET": "dsr-test-secret",
            "PYOUTREACH_PYTAGSHIELD_SALT": "tag-test-salt",
            "RUST_LOG": "error",
            **self.env,
        }
        self.process = subprocess.Popen([binary(), "serve"], env=env)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                socket.create_connection(("127.0.0.1", self.port), 0.2).close()
                return
            except OSError:
                assert self.process.poll() is None, "the server stopped at startup"
                time.sleep(0.05)
        raise AssertionError("the server did not start")

    def kill(self):
        self.process.kill()
        self.process.wait()


def two_step(name_event):
    return {
        "trigger": {"kind": "event", "event_type": name_event},
        "entry": "a",
        "nodes": [
            {"id": "a", "kind": "message", "channel": "sms", "template": "hi", "next": "pause"},
            {"id": "pause", "kind": "delay", "seconds": 1, "next": "b"},
            {"id": "b", "kind": "message", "channel": "email", "template": "bye", "next": "end"},
            {"id": "end", "kind": "end"},
        ],
    }


class PackageTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.world = World()
        cls.server = Server(cls.world)
        cls.client = Client(f"http://127.0.0.1:{cls.server.port}", KEY)
        cls.client.save_template("hi", "sms", 'Hi {{ profile["core/person@1.0"].first_name }}')
        cls.client.save_template("bye", "email", "<p>{{ event.n | default: 'bye' }}</p>", subject="Bye")

    @classmethod
    def tearDownClass(cls):
        cls.server.kill()

    def test_command_line(self):
        version = subprocess.run([binary(), "--version"], capture_output=True, text=True, check=True)
        self.assertRegex(version.stdout, r"^pyoutreach \d+\.\d+\.\d+")
        bad = subprocess.run([binary(), "serve"], capture_output=True, text=True, env={"PATH": os.environ["PATH"], "SYSTEMROOT": os.environ.get("SYSTEMROOT", "")})
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("DATABASE_URL", bad.stderr)

    def test_errors(self):
        with self.assertRaises(OutreachError) as e:
            Client(self.client.url, "not-a-real-api-key").journeys()
        self.assertEqual(e.exception.status, 401)
        journey = self.client.create_journey("broken", {"nodes": []})
        with self.assertRaises(OutreachError) as e:
            self.client.publish(journey["id"])
        self.assertTrue(e.exception.issues)
        with self.assertRaises(OutreachError) as e:
            Client(f"http://127.0.0.1:{free_port()}", KEY, retries=0).journeys()
        self.assertIsNone(e.exception.status)
        with self.assertRaises(ValueError):
            self.client.send_event("x", "c", occurred_at=datetime(2026, 1, 1))
        self.assertNotIn(KEY, repr(self.client))

    def test_data_safety_and_audiences(self):
        bad = self.client.send_event("visit", "null", batch_id="load-1")
        self.assertEqual(bad["status"], "quarantined")
        self.client.discard(bad["quarantine_id"])
        preview = self.client.import_audience("list", ["a1", "a1", "None"], dry_run=True)
        self.assertEqual((preview["to_add"], preview["duplicates"], preview["invalid"]), (1, 1, 1))
        done = self.client.import_audience("list", csv=b"customer_id,x\na1,1\na2,2\n", name="My list")
        self.assertEqual(done["to_add"], 2)
        listed = next(a for a in self.client.audiences() if a["audience_id"] == "list")
        self.assertEqual((listed["members"], listed["name"]), (2, "My list"))
        self.assertTrue(self.client.retire_audience("list")["retired"])
        self.client.reactivate_audience("list")

    def test_started_by_hook_and_on_a_schedule(self):
        hooked = self.client.create_journey("hooked", {
            "trigger": {"kind": "webhook", "customer_path": ["who"]},
            "entry": "b",
            "nodes": [
                {"id": "b", "kind": "message", "channel": "email", "template": "bye", "next": "end",
                 "wait": {"amount": 1, "unit": "minutes"}},
                {"id": "end", "kind": "end"},
            ],
        })
        self.client.publish(hooked["id"])
        path = self.client.journey_hook(hooked["id"])["path"]
        anyone = Client(self.client.url, "no-key-needed")
        first = anyone.start_by_hook(path, {"who": "wendy", "n": "hooked"}, idempotency_key="order-1")
        again = anyone.start_by_hook(path, {"who": "wendy", "n": "hooked"}, idempotency_key="order-1")
        self.assertEqual((first["result"], again["result"]), ("entered", "duplicate"))
        self.client.remove_journey_hook(hooked["id"])
        with self.assertRaises(OutreachError) as e:
            anyone.start_by_hook(path, {"who": "wendy"})
        self.assertEqual(e.exception.status, 404)

        start = (datetime.now(timezone.utc) + timedelta(hours=1)).isoformat()
        weekly = self.client.create_journey("weekly", {
            "trigger": {"kind": "schedule", "everyone": True, "start": start, "every": 1, "unit": "weeks"},
            "entry": "end",
            "nodes": [{"id": "end", "kind": "end"}],
        })
        self.client.publish(weekly["id"])
        self.assertEqual(self.client.schedule(weekly["id"])["entered"], 0)
        self.assertTrue(self.client.schedule(weekly["id"])["next_run_at"].startswith(start[:16]))

    def test_reports_and_send_times(self):
        overview = self.client.report("overview", from_=datetime.now(timezone.utc) - timedelta(days=7))
        self.assertEqual(len(overview["days"]), 8)
        best = self.client.best_time("nobody-yet", timezone="Asia/Kolkata")
        self.assertEqual((best["zone"], best["basis"], len(best["shares"])), ("Asia/Kolkata", "none", 24))
        weekend = self.client.best_time("nobody-yet", days="weekends", within_hours=12)
        self.assertEqual(len(weekend["weekend"]["shares"]), 24)
        self.assertIn(weekend["why"]["day"], ("weekend",))

    def test_backfill_and_late_data(self):
        old = (datetime.now(timezone.utc) - timedelta(days=90)).isoformat()
        rows = [{"event_id": f"hist-{i}", "event_name": "order.paid", "event_timestamp": old, "customer_id": f"h{i}"} for i in range(3)]
        done = self.client.backfill("history-py", rows)
        self.assertEqual((done["accepted"], done["batch_id"]), (3, "history-py"))
        csv = "event_id,event_name,event_timestamp,customer_id,plan\nhist-9,signup," + old + ",h9,pro\n"
        self.assertEqual(self.client.backfill("history-py-2", csv=csv)["accepted"], 1)
        self.assertEqual(self.client.backfill("history-py", rows)["duplicates"], 3)
        with self.assertRaises(OutreachError):
            self.client.request("POST", "/v1/analytics/backfill", rows)
        self.client.cancel_batch("history-py")
        late = self.client.report("freshness")
        self.assertEqual(late["window_days"], 30)

    def test_archiving(self):
        old = self.client.create_journey("old campaign", two_step("old.campaign"))
        self.client.publish(old["id"])
        done = self.client.archive_journey(old["id"], running="cancel")
        self.assertEqual(done["state"], "archived")
        self.assertNotIn(old["id"], [j["id"] for j in self.client.journeys()])
        self.assertIn(old["id"], [j["id"] for j in self.client.journeys(archived=True)])
        with self.assertRaises(OutreachError) as e:
            self.client.publish(old["id"])
        self.assertEqual(e.exception.status, 409)
        back = self.client.restore_journey(old["id"])
        self.assertIsNone(back["archived_at"])
        with self.assertRaises(OutreachError) as e:
            self.client.set_archive_policy(executions_after_days=5)
        self.assertEqual(e.exception.status, 422)
        policy = self.client.set_archive_policy(executions_after_days=90, events_after_days=30)
        self.assertEqual(policy["executions_after_days"], 90)
        self.assertEqual(self.client.archive_policy()["events_after_days"], 30)
        with self.assertRaises(OutreachError):
            self.client.set_archive_policy(delete_history_after_days=365)
        policy = self.client.set_archive_policy(executions_after_days=90, delete_history_after_days=365)
        self.assertEqual(policy["delete_history_after_days"], 365)
        self.client.set_archive_policy(executions_after_days=90, events_after_days=30)
        overview = self.client.archive()
        self.assertIn("archived_executions", overview["sizes"])
        self.assertEqual(self.client.executions(archived=True), [])
        self.client.import_audience("shelved", ["s1", "s2"])
        self.assertEqual(self.client.archive_audience("shelved")["members_moved"], 2)
        self.client.restore_audience("shelved")
        listed = next(a for a in self.client.audiences() if a["audience_id"] == "shelved")
        self.assertEqual(listed["members"], 2)
        self.client.reactivate_audience("shelved")

    def test_sandbox_to_live(self):
        box = self.client.create_sandbox("rehearsal")["id"]
        staged = self.client.in_sandbox(box)
        journey = staged.create_journey("planned", two_step("planned.event"))
        staged.publish(journey["id"])
        self.client.add_test_customer(box, "tess", {"core/person@1.0": {"first_name": "Tess"}})
        start = datetime.fromisoformat(next(b for b in self.client.sandboxes() if b["id"] == box)["now"].replace("Z", "+00:00")[:26].split("+")[0]).replace(tzinfo=timezone.utc)
        run = staged.send_event("planned.event", "tess")["entries"][0]["execution_id"]
        end = self.client.advance(box, 3600)
        self.assertTrue(end["reached"])
        self.assertGreater(datetime.fromisoformat(end["now"][:19]).replace(tzinfo=timezone.utc), start + timedelta(minutes=59))
        seen = staged.execution(run)
        self.assertEqual(seen["status"], "completed")
        self.assertEqual(seen["messages"][0]["rendered"]["body"], "Hi Tess")
        self.assertFalse([d for d in self.world.delivered if d[1]["customer_id"] == "tess"])
        live = self.client.promote(box, journey["id"])
        self.assertEqual(live["version"], 1)
        self.client.unpublish(live["journey_id"])
        self.client.delete_sandbox(box)

    def test_whatsapp_and_campaigns(self):
        """The client's calls fit the server. Without a number nothing can be sent."""
        setup = self.client.whatsapp()
        self.assertIsNone(setup["account"])
        self.assertEqual(setup["webhook_path"], f"/v1/webhooks/whatsapp/{TENANT}")
        with self.assertRaises(OutreachError) as e:
            self.client.set_whatsapp("1", "2", token_env="PYOUTREACH_SECRET_NOT_MINE", app_secret_env="PYOUTREACH_SECRET_A", verify_token_env="PYOUTREACH_SECRET_B")
        self.assertEqual(e.exception.status, 422)
        for listing in (self.client.whatsapp_templates(), self.client.conversations(unread=True, q="tea"), self.client.campaigns(), self.client.proposals()):
            self.assertEqual(listing, [])
        nobody = str(uuid.uuid4())
        for call in (
            lambda: self.client.conversation_messages(nobody),
            lambda: self.client.reply(nobody, "hello", send_at=datetime.now(timezone.utc) + timedelta(hours=1)),
            lambda: self.client.cancel_reply(nobody, nobody),
            lambda: self.client.hand_over(nobody, "wants an offer", to="sales"),
            lambda: self.client.agent_task(nobody),
            lambda: self.client.campaign(nobody),
            lambda: self.client.control_campaign(nobody, "pause"),
            lambda: self.client.decide(nobody, True),
        ):
            with self.assertRaises(OutreachError) as e:
                call()
            self.assertEqual(e.exception.status, 404)
        for call in (self.client.check_campaign, self.client.create_campaign):
            with self.assertRaises(OutreachError) as e:
                call({"name": "x", "everyone": True, "template": "nope"})
            self.assertEqual(e.exception.status, 404)

    def test_channels_agents_and_the_backlog(self):
        chat = self.client.add_channel("web_chat", "Website", "website", anonymous=True)
        self.assertIn(chat["id"], [c["id"] for c in self.client.channels()])
        self.client.register_agent("helper", "Helper", "http", "https://agent.example/ask", parties=["customer"])
        self.assertEqual([a["key"] for a in self.client.agents()], ["helper"])
        with self.assertRaises(OutreachError) as e:
            self.client.ask_agent("nobody", "hello?")
        self.assertEqual(e.exception.status, 404)
        self.assertEqual(self.client.whatsapp_numbers(), [])
        for call in (self.client.whatsapp_signup_link, lambda: self.client.create_whatsapp_template({"name": "a", "language": "en", "category": "UTILITY", "body": "Hi"})):
            with self.assertRaises(OutreachError):
                call()
        self.assertIsNotNone(self.client.usage())
        self.assertIn("items", self.client.message_outcomes(limit=10))
        self.assertIn("waiting", self.client.backlog())
        self.client.retry_runs(str(uuid.uuid4()))
        self.client.resend(message_ids=[str(uuid.uuid4())])
        with self.assertRaises(OutreachError):
            self.client.resend(message_ids=[str(uuid.uuid4())], statuses=["unknown"])
        self.client.link_customer("linked-1", "linked-2")
        self.assertIn("own", self.client.best_time("linked-1", goal="reply", channel="whatsapp"))

    def test_survives_being_killed(self):
        """Kills the server over and over while customers move through."""
        journey = self.client.create_journey("durable", two_step("order.placed"))
        self.client.publish(journey["id"])
        customers = [str(uuid.uuid4()) for _ in range(150)]
        stop = threading.Event()
        kills = []
        # Slow to answer, so that kills land between a delivery and its answer.
        self.world.slow = 0.1
        self.addCleanup(setattr, self.world, "slow", 0)

        def killer():
            while not stop.wait(random.uniform(0.05, 0.5)):
                self.server.kill()
                kills.append(time.time())
                self.server.start()

        thread = threading.Thread(target=killer)
        thread.start()
        patient = Client(self.client.url, KEY, retries=10)
        try:
            for n, customer in enumerate(customers):
                result = patient.send_event("order.placed", customer, {"n": n})
                self.assertEqual(result["status"], "accepted")
                time.sleep(0.04)
            while len(kills) < 15:
                time.sleep(0.1)
        finally:
            stop.set()
            thread.join()
        # Work a killed worker had claimed is picked up when its lease ends.
        deadline = time.time() + 180
        while time.time() < deadline:
            runs = self.client.executions(journey_id=journey["id"], limit=1000)
            if all(r["status"] == "completed" for r in runs):
                break
            time.sleep(1)
        self.assertEqual(sorted(r["customer_id"] for r in runs), sorted(customers))
        self.assertEqual({r["status"] for r in runs}, {"completed"})
        deadline = time.time() + 180
        mine = set(customers)
        while time.time() < deadline:
            messages = [m for r in runs for m in self.client.execution(r["id"])["messages"]]
            if not any(m["status"] in ("queued", "sending") for m in messages):
                break
            time.sleep(1)
        late = [m for m in messages if m["status"] != "sent"]
        self.assertEqual(late, [], "every message is sent")
        sent = [(m["customer_id"], m["template"]) for i, m in {i: m for i, m in self.world.delivered}.items() if m["customer_id"] in mine]
        self.assertEqual(len(sent), 300, "every customer got both messages")
        self.assertEqual(len(set(sent)), 300, "and no message was created twice")
        repeats = len([i for i, m in self.world.delivered if m["customer_id"] in mine]) - 300
        self.assertGreater(repeats, 0, "no kill landed mid-delivery, so this proved nothing")
        print(f"[{len(kills)} kills, {repeats} interrupted deliveries repeated under the same id]", end=" ")
        for run in runs:
            steps = [s["node_id"] for s in self.client.execution(run["id"])["steps"] if s["phase"] == "done"]
            self.assertEqual(steps, ["a", "pause", "b", "end"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
