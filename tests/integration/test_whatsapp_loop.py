"""One person, all four products, over WhatsApp and back. Every program is real;
only Meta is a stand-in, and so is the collector of traces:

Squid-CRM -> PyCustomerHub -> PyReverseETL -> PyOutreach -> WhatsApp, and what
became of it -> PyReverseETL -> PyCustomerHub and Squid-CRM's timeline.

Needs what test_audience_route.py and test_squid_crm.py need, each with empty
databases.
"""

import base64
import hashlib
import hmac
import json
import os
import re
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from subprocess import run

sys.path.insert(0, str(Path(__file__).parent))
import test_pycustomerhub as hub  # noqa: E402
import test_squid_crm as squid  # noqa: E402
from test_pycustomerhub import KEY, TENANT, eventually  # noqa: E402
from test_pyoutreach import Server, World, free_port  # noqa: E402

from pyoutreach import Client  # noqa: E402

APP_SECRET, HOOK_SECRET = "meta-app-secret", "squid-webhook-secret"
PHONE = "4917012345678"


class Outside(ThreadingHTTPServer):
    """Meta, and a collector of traces and logs."""

    daemon_threads = True

    def __init__(self):
        self.sent, self.telemetry = [], []
        super().__init__(("127.0.0.1", 0), Answer)
        self.url = f"http://127.0.0.1:{self.server_address[1]}"
        threading.Thread(target=self.serve_forever, daemon=True).start()


class Answer(BaseHTTPRequestHandler):
    def reply(self, body):
        raw = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        if "/message_templates" in self.path:
            self.reply({"data": [{"id": "1", "name": "spring_sale", "language": "en_US", "status": "APPROVED", "category": "MARKETING",
                                  "components": [{"type": "BODY", "text": "Hi {{1}}, spring is here"}]}]})
        else:
            self.reply({"display_phone_number": "+49 30 1", "verified_name": "Shop", "quality_rating": "GREEN",
                        "whatsapp_business_manager_messaging_limit": "TIER_1K"})

    def do_POST(self):
        body = self.rfile.read(int(self.headers["content-length"]))
        if self.path.startswith("/v1/"):
            self.server.telemetry.append((self.path, body))
            return self.reply({})
        sent = json.loads(body)
        self.server.sent.append(sent)
        self.reply({"messages": [{"id": f"wamid.{len(self.server.sent)}"}], "contacts": [{"wa_id": sent.get("to")}]})

    def log_message(self, *args):
        pass


class Loop(unittest.TestCase):
    """Borrows how each program is started and spoken to from its own test."""

    hub_up, squid_up = hub.HubTest.__dict__["up"], squid.SquidTest.__dict__["up"]
    api_key = squid.SquidTest.__dict__["api_key"]
    hub, crm, graphql = hub.HubTest.__dict__["hub"], squid.SquidTest.__dict__["crm"], squid.SquidTest.__dict__["graphql"]

    @classmethod
    def begin(cls, command, env, **more):
        process = hub.subprocess.Popen(command, env=env, **more)
        cls.addClassCleanup(process.wait)
        cls.addClassCleanup(process.kill)
        return process

    @classmethod
    def setUpClass(cls):
        cls.outside, cls.world = Outside(), World()
        cls.otel = {"OTEL_EXPORTER_OTLP_ENDPOINT": cls.outside.url, "OTEL_BSP_SCHEDULE_DELAY": "200", "OTEL_BLRP_SCHEDULE_DELAY": "200"}
        base = {**os.environ, **cls.otel, "RUST_LOG": "info"}
        quiet = {"stdout": hub.subprocess.DEVNULL, "stderr": hub.subprocess.DEVNULL}

        crm_port, cls.port, out_port = free_port(), free_port(), free_port()
        cls.url = f"http://127.0.0.1:{crm_port}"
        cls.begin([os.environ["SQUID_BIN"]], {**base, "DATABASE_URL": os.environ["SQUID_TEST_DATABASE_URL"], "APP_SECRET": "x" * 40,
                                              "BIND_ADDR": f"127.0.0.1:{crm_port}", "HTTP_JOB_ALLOWED_HOSTS": "127.0.0.1"}, **quiet)
        eventually(cls.squid_up, "Squid-CRM starts")
        new = cls.crm("POST", "/auth/signup", {"email": "owner@example.com", "password": "a-test-password", "workspaceName": "Shop"})
        cls.token = new["tokens"]["accessOrWorkspaceAgnosticToken"]["token"]

        broker = cls.begin([hub.BIN / "examples/mock_broker"], os.environ, stdin=hub.subprocess.PIPE, stdout=hub.subprocess.PIPE,
                           stderr=hub.subprocess.DEVNULL, text=True)
        env = {**base, "DATABASE_URL": hub.HUB_DB, "KAFKA_BROKERS": broker.stdout.readline().strip(), "PORT": str(cls.port),
               "PYCUSTOMERHUB_API_KEYS": json.dumps({"hub-key": {"tenant_id": TENANT, "role": "admin"}}),
               "PYCUSTOMERHUB_SQUID_CRM_WORKSPACES": json.dumps({new["workspace"]["id"]: {"tenant_id": TENANT, "secret": HOOK_SECRET}}),
               "PCH_OUTREACH_SECRET": "hub-webhook-secret", "PCH_OUTREACH_URL": f"http://127.0.0.1:{out_port}"}
        cls.begin([hub.BIN / "api"], env, **quiet)
        eventually(cls.hub_up, "the Hub starts")
        cls.begin([hub.BIN / "worker"], env, **quiet)
        cls.graphql("mutation($input: CreateWebhookInput!) { createWebhook(input: $input) { id } }", {"input": {
            "targetUrl": f"http://127.0.0.1:{cls.port}/v1/squid-crm", "operations": ["*"], "secret": HOOK_SECRET}})

        secrets = {"WA_TOKEN": "EAAmeta-token", "WA_APP": APP_SECRET, "WA_VERIFY": "verify-me"}
        free = Server.__init__.__globals__["free_port"]
        Server.__init__.__globals__["free_port"] = lambda: out_port
        try:
            cls.server = Server(cls.world, PYOUTREACH_HUB_URL=f"http://127.0.0.1:{cls.port}", PYOUTREACH_HUB_API_KEY="hub-key",
                                PYOUTREACH_HUB_WEBHOOK_SECRET="hub-webhook-secret", PYOUTREACH_META_URL=cls.outside.url,
                                PYOUTREACH_TENANT_SECRETS=json.dumps({TENANT: list(secrets)}), RUST_LOG="info",
                                **{f"PYOUTREACH_SECRET_{k}": v for k, v in secrets.items()}, **cls.otel)
        finally:
            Server.__init__.__globals__["free_port"] = free
        cls.addClassCleanup(cls.server.kill)
        cls.client = Client(f"http://127.0.0.1:{out_port}", KEY)

        cls.dir, cls.state_key = tempfile.mkdtemp(), base64.urlsafe_b64encode(os.urandom(32)).decode()
        cls.token = crm_key = cls.api_key()
        hub_at, out_at = f"http://127.0.0.1:{cls.port}", cls.client.url
        cls.route("audiences", f"{hub_at}/audiences/changes", "event_id", "hub-key",
                  to_pyoutreach=(f"{out_at}/v1/sources/pyreverseetl/audience-changes", KEY))
        cls.route("people", f"{hub_at}/identities/changes", "global_customer_id", "hub-key",
                  people_to_crm=(f"{cls.url}/rest/crm/ingest/pyoutreach/people", crm_key))
        cls.route("outcomes", f"{out_at}/v1/message-outcomes", "event_id", KEY,
                  outcomes_to_hub=(f"{hub_at}/messages/outcomes", "hub-key"),
                  outcomes_to_crm=(f"{cls.url}/rest/crm/ingest/pyoutreach/messages", crm_key))

    @classmethod
    def etl(cls, *args):
        env = {**os.environ, **cls.otel, "PYREVERSEETL_STATE_PATH": f"{cls.dir}/state.json", "PYREVERSEETL_STATE_KEY": cls.state_key}
        out = run([os.environ["PYREVERSEETL_BIN"], *args], env=env, capture_output=True, text=True)
        assert "{" in out.stdout, out.stderr
        return json.loads(out.stdout[out.stdout.index("{"):])

    @classmethod
    def route(cls, name, url, id_field, token, **targets):
        cls.etl("create-workflow", name, name, "api", name, "--source-config",
                json.dumps({"url": url, "id_field": id_field, "auth": {"type": "bearer", "token": token}}))
        for activation, (target, key) in targets.items():
            cls.etl("create-activation", activation, name, "webhook", "--dest-config",
                    json.dumps({"url": target, "auth": {"type": "bearer", "token": key}}))

    def sync(self, *activations):
        for a in activations:
            done = self.etl("execute", a, "--idempotency-store", f"{self.dir}/{a}.db", "--dlq-store", f"{self.dir}/{a}-dlq.db")
            self.assertFalse(done.get("rows_failed"), done)

    def from_meta(self, value):
        body = json.dumps({"object": "whatsapp_business_account", "entry": [{"id": "900", "changes": [{
            "field": "messages", "value": {"metadata": {"phone_number_id": "100"}, **value}}]}]}).encode()
        mac = hmac.new(APP_SECRET.encode(), body, hashlib.sha256).hexdigest()
        request = hub.urllib.request.Request(f"{self.client.url}/v1/webhooks/whatsapp/{TENANT}", body, {"x-hub-signature-256": f"sha256={mac}"})
        self.assertEqual(hub.urllib.request.urlopen(request).status, 200)

    def timeline(self, person):
        reply = self.crm("GET", f"/rest/crm/records/person/{person}/timeline?limit=200")
        return [i for i in reply["items"] if i.get("source") == "PYOUTREACH"]

    def test_there_and_back(self):
        # Ann is entered in the CRM, and the Hub hears of her.
        ann = self.crm("POST", "/rest/people", {
            "name": {"firstName": "Ann", "lastName": "Lee"}, "emails": {"primaryEmail": "ann@example.com"},
            "phones": {"primaryPhoneNumber": "17012345678", "primaryPhoneCallingCode": "+49", "primaryPhoneCountryCode": "DE"},
        })["data"]["createPerson"]["id"]
        profile = eventually(lambda: next((i["global_customer_id"] for i in self.hub("GET", "/identities/changes")[1]["items"]
                                           if ann in json.dumps(i)), None), "Ann reaches the Hub")
        status, reply = self.hub("POST", "/consent", {"tenant_id": TENANT, "profile_id": profile, "purpose": "whatsapp", "granted": True, "source": "form"})
        self.assertEqual(status, 201, reply)

        # A segment there becomes an audience in PyOutreach.
        status, audience = self.hub("POST", "/audiences", {"tenant_id": TENANT, "name": "Everyone called Ann", "conditions": {
            "attribute": {"mixin": "core/person@1.0", "field": "first_name", "op": "equals", "value": "Ann"}}})
        self.assertEqual(status, 201, audience)
        eventually(lambda: hub.sql(f"select count(*) from audience_membership_events where audience_id='{audience['id']}'") == "1",
                   "Ann joins the audience", 90)
        self.sync("to_pyoutreach", "people_to_crm")

        # A campaign goes to it over WhatsApp, once.
        connected = self.client.set_whatsapp("100", "900", token_env="PYOUTREACH_SECRET_WA_TOKEN",
                                             app_secret_env="PYOUTREACH_SECRET_WA_APP", verify_token_env="PYOUTREACH_SECRET_WA_VERIFY")
        self.assertEqual(connected["status"], "connected", connected)
        self.client.sync_whatsapp_templates()
        self.client.connect_whatsapp_template("spring", "spring_sale", "en_US",
                                              body={"1": "{{ profile['core/person@1.0'].first_name }}"})
        campaign = self.client.create_campaign({"name": "Spring sale", "template": "spring", "audience_id": audience["id"]})
        sent = eventually(lambda: [m for m in self.outside.sent if m.get("type") == "template"], "the campaign reaches WhatsApp")
        self.assertEqual((sent[0]["to"].lstrip("+"), sent[0]["template"]["components"][0]["parameters"][0]["text"]), (PHONE, "Ann"))

        # Meta says it was read; Ann answers, and wants no more after that.
        now = str(int(time.time()))
        for state in ("delivered", "read"):
            self.from_meta({"statuses": [{"id": "wamid.1", "status": state, "timestamp": now, "recipient_id": PHONE}]})
        for n, text in enumerate(("How much is it?", "STOP")):
            self.from_meta({"contacts": [{"wa_id": PHONE, "profile": {"name": "Ann"}}], "messages": [{
                "id": f"wamid.in{n}", "from": PHONE, "timestamp": now, "type": "text", "text": {"body": text},
                **({"context": {"id": "wamid.1"}} if n == 0 else {})}]})
        conversation = eventually(lambda: self.client.conversations(customer_id=profile), "her answer is hers")[0]
        self.client.hand_over(conversation["id"], "wants a price", to="sales")
        eventually(lambda: self.hub("POST", "/consent/decisions", {"tenant_id": TENANT, "profile_id": profile, "action": "WHATSAPP_MARKETING"})[1]
                   .get("allowed") is False, "the opt-out reaches the Hub without any sync")
        eventually(lambda: self.client.campaign(campaign["id"])["results"]["replied"] == 1, "the answer counts for the campaign")

        # What became of it goes back, however often it is fetched.
        def back():
            self.sync("outcomes_to_hub", "outcomes_to_crm")
            verbs = {e["verb"] for i in self.timeline(ann) for e in (i.get("properties") or {}).get("events", [])}
            return {"sent", "delivered", "opened", "received"} <= verbs and verbs
        verbs = eventually(back, "Squid-CRM shows it on her timeline")
        before = len(self.timeline(ann))
        self.sync("outcomes_to_hub", "outcomes_to_crm")
        self.assertEqual(len(self.timeline(ann)), before, verbs)
        tasks = eventually(lambda: [t for t in self.crm("GET", "/rest/tasks")["data"]["tasks"] if "wants a price" in t["title"]],
                           "sales gets a task")
        self.assertEqual(len(tasks), 1)

        # And the Hub can group people by it.
        counted = eventually(lambda: self.hub("POST", "/audiences/from-messages", {
            "tenant_id": TENANT, "outcome": "replied", "campaign": "Spring sale"})[1].get("size"), "the Hub counts answers")
        self.assertEqual(counted, 1)

        # Errors and traces of all four arrive in one place, without who it was.
        names = (b"squid-crm", b"pycustomerhub", b"pyoutreach", b"pyreverseetl")
        everything = lambda: b"".join(b for _, b in self.outside.telemetry)  # noqa: E731
        eventually(lambda: all(n in everything() for n in names), "all four report")
        self.assertFalse(re.search(rb"17012345678|ann@example\.com|EAAmeta-token|How much", everything()))
        shared = self.one_trace()
        self.assertGreaterEqual(len(shared), 2, "a sync and what it calls are one trace")

    def one_trace(self):
        """The products that took part in the trace with most of them."""
        from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest
        seen = {}
        for path, body in self.outside.telemetry:
            if path != "/v1/traces":
                continue
            for resource in ExportTraceServiceRequest.FromString(body).resource_spans:
                name = next(a.value.string_value for a in resource.resource.attributes if a.key == "service.name")
                for scope in resource.scope_spans:
                    for span in scope.spans:
                        seen.setdefault(span.trace_id, set()).add(name)
        return max(seen.values(), key=len, default=set())


if __name__ == "__main__":
    unittest.main(verbosity=2)
