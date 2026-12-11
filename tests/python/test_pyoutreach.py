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

    def __init__(self):
        self.delivered = []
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

    def test_survives_being_killed(self):
        """Kills the server over and over while customers move through."""
        journey = self.client.create_journey("durable", two_step("order.placed"))
        self.client.publish(journey["id"])
        customers = [str(uuid.uuid4()) for _ in range(150)]
        stop = threading.Event()
        kills = []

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
        deadline = time.time() + 90
        mine = set(customers)
        while time.time() < deadline:
            ids = {i for i, m in self.world.delivered if m["customer_id"] in mine}
            if len(ids) == 300:
                break
            time.sleep(1)
        late = [m for r in runs for m in self.client.execution(r["id"])["messages"] if m["status"] != "sent"]
        self.assertEqual(late, [], "every message is sent")
        sent = [(m["customer_id"], m["template"]) for i, m in {i: m for i, m in self.world.delivered}.items() if m["customer_id"] in mine]
        self.assertEqual(len(sent), 300, "every customer got both messages")
        self.assertEqual(len(set(sent)), 300, "and no message was created twice")
        retried = sum(r["attempts"] for r in runs)
        print(f"[{len(kills)} kills, {len(self.world.delivered)} deliveries for 300 messages, {retried} open retries]", end=" ")
        for run in runs:
            steps = [s["node_id"] for s in self.client.execution(run["id"])["steps"] if s["phase"] == "done"]
            self.assertEqual(steps, ["a", "pause", "b", "end"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
