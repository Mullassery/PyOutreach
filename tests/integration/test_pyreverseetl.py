"""The real chain: PyCustomerHub's table -> PyReverseETL -> PyOutreach.

Runs the actual PyReverseETL command against a real database and the real
PyOutreach server. Needs PYOUTREACH_TEST_DATABASE_URL (an empty database) and
PYREVERSEETL_BIN (the pyreverseetl command).
"""

import base64
import json
import os
import subprocess
import sys
import tempfile
import unittest
import uuid
from pathlib import Path
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).parents[1] / "python"))
from test_pyoutreach import DATABASE, KEY, TENANT, Server, World  # noqa: E402

from pyoutreach import Client  # noqa: E402

VIEW = Path(__file__).parents[2] / "docs" / "pyreverseetl_source.sql"
# The columns PyCustomerHub's migration gives this table.
TABLE = """
CREATE TABLE audience_membership_events (
    id uuid PRIMARY KEY, tenant_id uuid NOT NULL, audience_id uuid NOT NULL,
    profile_id uuid NOT NULL, kind text NOT NULL, created_at timestamptz NOT NULL DEFAULT now());
"""


def sql(text):
    subprocess.run(["psql", DATABASE, "-qv", "ON_ERROR_STOP=1", "-c", text], check=True)


class Chain(unittest.TestCase):
    def setUp(self):
        self.server = Server(World())
        self.addCleanup(self.server.kill)
        self.client = Client(f"http://127.0.0.1:{self.server.port}", KEY)
        self.audience = str(uuid.uuid4())
        self.dir = tempfile.mkdtemp()
        # Its documented key for headless use, so the OS keychain is not involved.
        self.key = base64.urlsafe_b64encode(os.urandom(32)).decode()
        sql(TABLE + VIEW.read_text())

    def change(self, profile, kind):
        sql(
            "INSERT INTO audience_membership_events VALUES "
            f"('{uuid.uuid4()}','{TENANT}','{self.audience}','{profile}','{kind}', clock_timestamp())"
        )

    def run_etl(self, *args):
        env = {**os.environ, "PYREVERSEETL_STATE_PATH": f"{self.dir}/state.json", "PYREVERSEETL_STATE_KEY": self.key}
        out = subprocess.run([os.environ["PYREVERSEETL_BIN"], *args], env=env, capture_output=True, text=True)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        return json.loads(out.stdout[out.stdout.index("{"):])

    def sync(self):
        stores = ["--idempotency-store", f"{self.dir}/sent.db", "--dlq-store", f"{self.dir}/dlq.db"]
        return self.run_etl("execute", "to_pyoutreach", *stores)

    def members(self):
        return next((a["members"] for a in self.client.audiences() if a["audience_id"] == self.audience), 0)

    def test_incremental_sync(self):
        journey = self.client.create_journey("vip", {
            "trigger": {"kind": "audience_entered", "audience_id": self.audience},
            "entry": "wait",
            "nodes": [
                {"id": "wait", "kind": "wait_for_event", "timeout_seconds": 3600, "on_timeout": "end",
                 "branches": [{"event_type": "audience.exited", "next": "left"}]},
                {"id": "left", "kind": "exit", "reason": "left"}, {"id": "end", "kind": "end"},
            ],
        })
        self.client.publish(journey["id"])
        db = urlsplit(DATABASE)
        url = f"{self.client.url}/v1/sources/pyreverseetl/audience-changes"
        self.run_etl("create-workflow", "audiences", "Audience changes", "postgres", "pyoutreach_audience_changes",
                     "--source-config", json.dumps({"host": db.hostname, "port": db.port or 5432, "database": db.path[1:],
                      "username": db.username, "password": db.password or ""}))
        self.run_etl("create-activation", "to_pyoutreach", "audiences", "webhook", "--dest-config",
                     json.dumps({"url": url, "auth": {"type": "bearer", "token": KEY}}))

        people = [str(uuid.uuid4()) for _ in range(20)]
        for p in people:
            self.change(p, "entered")
        first = self.sync()
        print("first run:", first)
        self.assertEqual(self.members(), 20)
        self.assertEqual(len(self.client.executions(journey_id=journey["id"])), 20)

        # Only what changed since is sent, and leaving is reported too.
        self.change(people[0], "exited")
        self.change(str(uuid.uuid4()), "entered")
        second = self.sync()
        print("second run:", second)
        self.assertEqual(second.get("rows_synced", second.get("rows_written")), 2)
        self.assertEqual(self.members(), 20)
        self.assertEqual(len(self.client.executions(journey_id=journey["id"])), 21)

        # Losing PyReverseETL's record of what it sent repeats everything; nobody enters twice.
        os.remove(f"{self.dir}/sent.db")
        print("third run:", self.sync())
        self.assertEqual(self.members(), 20)
        self.assertEqual(len(self.client.executions(journey_id=journey["id"])), 21)
        run = self.client.executions(journey_id=journey["id"], customer_id=people[0])[0]
        for _ in range(50):
            if self.client.execution(run["id"])["exit_reason"] == "left":
                break
            __import__("time").sleep(0.1)
        self.assertEqual(self.client.execution(run["id"])["exit_reason"], "left")


if __name__ == "__main__":
    unittest.main(verbosity=2)
