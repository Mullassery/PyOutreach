"""Squid-CRM straight into PyOutreach, without PyCustomerHub.

Runs the real Squid-CRM and PyOutreach servers. Needs two empty databases,
PYOUTREACH_TEST_DATABASE_URL and SQUID_TEST_DATABASE_URL, and SQUID_BIN: the
squid-crm-server command.
"""

import json
import os
import subprocess
import sys
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parents[1] / "python"))
from test_pyoutreach import KEY, TENANT, Server, World, free_port  # noqa: E402

from pyoutreach import Client, OutreachError  # noqa: E402

SECRET = "squid-webhook-secret"
NAME = "{{ profile['core/person@1.0'].first_name }}"


def eventually(check, what, seconds=40):
    deadline = time.time() + seconds
    while time.time() < deadline:
        found = check()
        if found:
            return found
        time.sleep(0.1)
    raise AssertionError(f"never happened: {what}")


class SquidTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        port = free_port()
        cls.url = f"http://127.0.0.1:{port}"
        env = {**os.environ, "DATABASE_URL": os.environ["SQUID_TEST_DATABASE_URL"], "APP_SECRET": "x" * 40,
               "BIND_ADDR": f"127.0.0.1:{port}", "RUST_LOG": "error", "HTTP_JOB_ALLOWED_HOSTS": "127.0.0.1"}
        cls.squid = subprocess.Popen([os.environ["SQUID_BIN"]], env=env)
        cls.addClassCleanup(cls.squid.kill)
        eventually(cls.up, "Squid-CRM starts")
        owner = {"email": "owner@example.com", "password": "a-test-password", "workspaceName": "Shop"}
        new = cls.crm("POST", "/auth/signup", owner)
        cls.token = new["tokens"]["accessOrWorkspaceAgnosticToken"]["token"]
        cls.login, cls.token = cls.token, cls.api_key()
        cls.world = World()
        workspaces = {new["workspace"]["id"]: {"tenant_id": TENANT, "secrets": [SECRET]}}
        cls.server = Server(cls.world, PYOUTREACH_HUB_URL="", PYOUTREACH_SQUID_CRM_WORKSPACES=json.dumps(workspaces))
        cls.addClassCleanup(cls.server.kill)
        cls.client = Client(f"http://127.0.0.1:{cls.server.port}", KEY)

    @classmethod
    def up(cls):
        try:
            return urllib.request.urlopen(cls.url + "/healthz", timeout=1).status == 200
        except OSError:
            return False

    @classmethod
    def crm(cls, method, path, body=None):
        headers = {"content-type": "application/json", "authorization": f"Bearer {getattr(cls, 'token', '')}"}
        raw = json.dumps(body).encode() if body is not None else None
        try:
            with urllib.request.urlopen(urllib.request.Request(cls.url + path, raw, headers, method=method)) as r:
                return json.loads(r.read())
        except urllib.error.HTTPError as e:
            raise AssertionError(f"Squid-CRM: {method} {path}: {e.code} {e.read()[:300]!r}") from None

    @classmethod
    def graphql(cls, query, variables):
        reply = cls.crm("POST", "/metadata", {"query": query, "variables": variables})
        assert not reply.get("errors"), reply
        return reply["data"]

    @classmethod
    def api_key(cls):
        """One for a program, with an administrator's role."""
        role = next(r["id"] for r in cls.graphql("{ getRoles { id label } }", {})["getRoles"] if r["label"] == "Admin")
        key = cls.graphql("mutation($input: CreateApiKeyInput!) { createApiKey(input: $input) { id } }",
                          {"input": {"name": "tests", "expiresAt": "2035-01-01T00:00:00.000Z", "roleId": role}})["createApiKey"]["id"]
        return cls.graphql("mutation($id: UUID!, $at: String!) { generateApiKeyToken(apiKeyId: $id, expiresAt: $at) { token } }",
                           {"id": key, "at": "2035-01-01T00:00:00.000Z"})["generateApiKeyToken"]["token"]

    def person(self, first, email):
        body = {"name": {"firstName": first, "lastName": "Lee"}, "emails": {"primaryEmail": email}}
        return self.crm("POST", "/rest/people", body)["data"]["createPerson"]["id"]

    def held(self, customer):
        try:
            return self.client.customer(customer)
        except OutreachError as e:
            return {"gone": e.status}

    def test_crm_to_message(self):
        c = self.client
        # Someone who was in the CRM before the webhook was set up.
        early = self.person("Early", "early@example.com")
        hook = {"targetUrl": f"http://127.0.0.1:{self.server.port}/v1/webhooks/squid-crm", "operations": ["*"], "secret": SECRET}
        type(self).token, key = self.login, self.token  # webhooks are an admin's to set up
        self.graphql("mutation($input: CreateWebhookInput!) { createWebhook(input: $input) { id } }", {"input": hook})
        type(self).token = key

        c.save_template("won", "sms", f"Thanks {NAME}: {{{{ event.name }}}}")
        is_won = {"compare": {"source": "event", "path": ["stage"], "op": "eq", "value": "CUSTOMER"}}
        journey = c.create_journey("Deal won", {
            "trigger": {"kind": "event", "event_type": "opportunity.updated", "condition": is_won, "key": ["id"]},
            "reentry": {"mode": "once"}, "entry": "m",
            "nodes": [{"id": "m", "kind": "message", "channel": "sms", "template": "won", "next": "end"}, {"id": "end", "kind": "end"}]})
        c.publish(journey["id"])

        self.assertEqual(self.held(early), {"gone": 404})
        self.assertGreaterEqual(c.load_squid_crm_people(self.url, self.token), 1)
        self.assertEqual(self.held(early)["profile"]["core/contact@1.0"]["email"], "early@example.com")

        ann = self.person("Ann", "ann@example.com")
        eventually(lambda: "profile" in self.held(ann), "a new person arrives by webhook")
        self.crm("PATCH", f"/rest/people/{ann}", {"name": {"firstName": "Anna", "lastName": "Lee"}})
        eventually(lambda: self.held(ann)["profile"]["core/person@1.0"]["first_name"] == "Anna", "an edit arrives")
        # Loading again must not undo what came in since.
        c.load_squid_crm_people(self.url, self.token)
        self.assertEqual(self.held(ann)["profile"]["core/person@1.0"]["first_name"], "Anna")

        def win(person, name):
            deal = self.crm("POST", "/rest/opportunities", {"name": name, "stage": "PROPOSAL", "pointOfContactId": person})
            deal = deal["data"]["createOpportunity"]["id"]
            for body in ({"name": name + "!"}, {"stage": "CUSTOMER"}, {"name": name}):
                self.crm("PATCH", f"/rest/opportunities/{deal}", body)

        c.update_customer(ann, marketing={"sms": True}, source="order form")
        win(ann, "Renewal")
        win(early, "First order")
        runs = lambda p: c.executions(journey_id=journey["id"], customer_id=p)  # noqa: E731
        eventually(lambda: runs(ann) and runs(early), "both deals start a journey")
        sent = eventually(lambda: [m for _, m in self.world.delivered], "Ann is thanked")
        time.sleep(1)
        self.assertEqual(len(self.world.delivered), 1, "once per deal, and nobody without permission")
        self.assertRegex(sent[0]["content"]["body"], "^Thanks Anna: Renewal")
        self.assertEqual(len(runs(ann)), 1)
        self.assertEqual(c.execution(runs(early)[0]["id"])["messages"][0]["status"], "queued")

        self.crm("DELETE", f"/rest/people/{early}?soft_delete=true")
        eventually(lambda: self.held(early).get("archived"), "an archived person is stopped")
        self.assertEqual(c.execution(runs(early)[0]["id"])["messages"][0]["status"], "suppressed")
        self.crm("DELETE", f"/rest/people/{ann}")
        eventually(lambda: self.held(ann) == {"gone": 410}, "a deleted person is erased")
        self.assertEqual(runs(ann), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
