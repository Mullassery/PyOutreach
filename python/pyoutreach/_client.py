"""A small client for the PyOutreach API. Standard library only."""

from __future__ import annotations

import json
import os
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from datetime import datetime, timezone
from typing import Any, Iterable, Mapping, Optional, Sequence, Union

Json = Any
Time = Union[datetime, str]


class OutreachError(Exception):
    """The server refused a request or could not be reached.

    ``status`` is the HTTP status, or ``None`` if there was no answer.
    ``issues`` lists what is wrong with a journey that cannot be published.
    """

    def __init__(self, message: str, status: Optional[int] = None, issues: Optional[list] = None):
        super().__init__(message)
        self.status = status
        self.issues = issues or []


def _time(value: Optional[Time]) -> Optional[str]:
    if isinstance(value, datetime):
        if value.tzinfo is None:
            raise ValueError("give the time a timezone, for example datetime.now(timezone.utc)")
        return value.isoformat()
    return value


class Client:
    """Talks to one PyOutreach server.

    ``url`` and ``api_key`` default to ``PYOUTREACH_URL`` and
    ``PYOUTREACH_API_KEY``. Use :meth:`in_sandbox` to work in a sandbox.
    """

    def __init__(
        self,
        url: Optional[str] = None,
        api_key: Optional[str] = None,
        *,
        timeout: float = 30.0,
        retries: int = 3,
        sandbox: Optional[str] = None,
    ):
        self.url = (url or os.environ.get("PYOUTREACH_URL", "http://127.0.0.1:8088")).rstrip("/")
        if not self.url.startswith(("http://", "https://")):
            raise ValueError("the server url must start with http:// or https://")
        key = api_key or os.environ.get("PYOUTREACH_API_KEY")
        if not key:
            raise ValueError("give an api_key or set PYOUTREACH_API_KEY")
        self._key = key
        self.timeout = timeout
        self.retries = retries
        self.sandbox = sandbox

    def __repr__(self) -> str:  # never shows the key
        return f"Client(url={self.url!r}, sandbox={self.sandbox!r})"

    def in_sandbox(self, sandbox_id: str) -> "Client":
        """The same client, with every call made inside this sandbox."""
        return Client(
            self.url, self._key, timeout=self.timeout, retries=self.retries, sandbox=sandbox_id
        )

    def request(
        self,
        method: str,
        path: str,
        body: Json = None,
        *,
        query: Optional[Mapping[str, Any]] = None,
        headers: Optional[Mapping[str, str]] = None,
        csv: Optional[bytes] = None,
        retry: bool = False,
    ) -> Json:
        """Any API call; the methods below cover the common ones.

        Set ``retry`` only for calls that are safe to repeat.
        """
        url = self.url + path
        if query:
            given = {k: str(v).lower() if isinstance(v, bool) else v for k, v in query.items() if v is not None}
            url += "?" + urllib.parse.urlencode(given)
        all_headers = {"authorization": f"Bearer {self._key}", **(headers or {})}
        if self.sandbox and not path.startswith("/v1/sandboxes"):
            all_headers["x-sandbox"] = self.sandbox
        if csv is not None:
            data, all_headers["content-type"] = csv, "text/csv"
        elif method == "GET":
            data = None
        else:
            data, all_headers["content-type"] = json.dumps({} if body is None else body).encode(), "application/json"
        attempts = 1 + (self.retries if retry or method == "GET" else 0)
        for attempt in range(attempts):
            last = attempt == attempts - 1
            try:
                request = urllib.request.Request(url, data=data, headers=all_headers, method=method)
                with urllib.request.urlopen(request, timeout=self.timeout) as response:
                    raw = response.read()
                    return json.loads(raw) if raw else None
            except urllib.error.HTTPError as e:
                raw = e.read()
                if e.code in (429, 502, 503, 504) and not last:
                    time.sleep(0.2 * 2**attempt)
                    continue
                try:
                    reply = json.loads(raw)
                    message, issues = reply["error"], reply.get("issues")
                except (ValueError, KeyError, TypeError):
                    message, issues = raw.decode(errors="replace")[:500] or str(e), None
                raise OutreachError(message, e.code, issues) from None
            except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
                if last:
                    raise OutreachError(f"could not reach {self.url}: {e}") from e
                time.sleep(0.2 * 2**attempt)
        raise AssertionError("unreachable")

    # ---- Data in ----

    def send_event(
        self,
        event_type: str,
        customer_id: str,
        data: Optional[Mapping[str, Json]] = None,
        *,
        event_id: Optional[str] = None,
        occurred_at: Optional[Time] = None,
        batch_id: Optional[str] = None,
    ) -> Json:
        """Send one event. Retried safely: the event id stays the same.

        Check ``result["status"]``: ``quarantined`` means it looked wrong and
        had no effect; ``result["problems"]`` says why.
        """
        body = {
            "event_id": event_id or str(uuid.uuid4()),
            "event_type": event_type,
            "customer_id": customer_id,
            "occurred_at": _time(occurred_at) or datetime.now(timezone.utc).isoformat(),
            "data": dict(data or {}),
        }
        headers = {"x-batch-id": batch_id} if batch_id else None
        return self.request("POST", "/v1/events", body, headers=headers, retry=True)

    def import_audience(
        self,
        audience_id: str,
        customer_ids: Optional[Iterable[str]] = None,
        *,
        csv: Optional[bytes] = None,
        name: Optional[str] = None,
        mode: str = "add",
        dry_run: bool = False,
        start_journeys: bool = False,
        skip_invalid: bool = False,
        confirm_removals: bool = False,
    ) -> Json:
        """Upload a list of customers, or CSV with a ``customer_id`` column.

        ``mode="replace"`` makes the list the whole audience. Nothing starts
        unless ``start_journeys`` is set; try ``dry_run`` first.
        """
        if (customer_ids is None) == (csv is None):
            raise ValueError("give either customer_ids or csv")
        options = {
            "audience_id": audience_id,
            "name": name,
            "mode": mode,
            "dry_run": dry_run,
            "start_journeys": start_journeys,
            "skip_invalid": skip_invalid,
            "confirm_removals": confirm_removals,
        }
        path = "/v1/audiences/import"
        if csv is not None:
            return self.request("POST", path, csv=csv, query=options)
        assert customer_ids is not None
        return self.request("POST", path, {**options, "customer_ids": list(customer_ids)})

    def audiences(self) -> Json:
        return self.request("GET", "/v1/audiences")

    def retire_audience(self, audience_id: str, *, force: bool = False, cancel_executions: bool = False) -> Json:
        body = {"force": force, "cancel_executions": cancel_executions}
        return self.request("POST", f"/v1/audiences/{_q(audience_id)}/retire", body)

    def reactivate_audience(self, audience_id: str) -> Json:
        """Back in use. An archived audience gets its members back first."""
        return self.request("POST", f"/v1/audiences/{_q(audience_id)}/reactivate")

    def archive_audience(self, audience_id: str) -> Json:
        """Retire it and set its members aside. Refused while a published journey uses it."""
        return self.request("POST", f"/v1/audiences/{_q(audience_id)}/archive")

    def restore_audience(self, audience_id: str) -> Json:
        """Bring the members back. It stays retired until reactivated."""
        return self.request("POST", f"/v1/audiences/{_q(audience_id)}/restore")

    def set_event_contract(self, event_type: str, fields: Iterable[Mapping[str, Json]]) -> None:
        """Say what an event must look like; anything else is quarantined."""
        self.request("PUT", f"/v1/event-contracts/{_q(event_type)}", {"fields": list(fields)})

    def quarantine(self, status: str = "open", limit: int = 100) -> Json:
        return self.request("GET", "/v1/quarantine", query={"status": status, "limit": limit})

    def release(self, quarantine_id: str, payload: Json = None, *, force: bool = False) -> Json:
        """Let a quarantined item through, optionally corrected."""
        return self.request("POST", f"/v1/quarantine/{_q(quarantine_id)}/release", {"payload": payload, "force": force})

    def discard(self, quarantine_id: str) -> None:
        self.request("POST", f"/v1/quarantine/{_q(quarantine_id)}/discard")

    def backfill(
        self,
        batch_id: str,
        rows: Optional[Sequence[Mapping[str, Any]]] = None,
        *,
        csv: Optional[Union[bytes, str]] = None,
    ) -> Json:
        """Load history or late data, for analytics only: nothing starts or
        moves a journey. Give ``rows`` as analytics events, or ``csv`` with a
        header row (``event_id``, ``event_name``, ``event_timestamp``,
        ``customer_id`` or ``anonymous_id``; other columns go into
        properties). Up to 100,000 rows; ``cancel_batch(batch_id)`` takes
        the whole load back. Safe to repeat: event ids count once."""
        if (rows is None) == (csv is None):
            raise ValueError("give rows or csv")
        query = {"batch_id": batch_id}
        if csv is not None:
            data = csv.encode() if isinstance(csv, str) else csv
            return self.request("POST", "/v1/analytics/backfill", query=query, csv=data, retry=True)
        return self.request("POST", "/v1/analytics/backfill", list(rows or []), query=query, retry=True)

    def cancel_batch(self, batch_id: str) -> Json:
        """Undo a bad load: stop what it started, withdraw what is unsent."""
        return self.request("POST", f"/v1/batches/{_q(batch_id)}/cancel")

    def data_health(self) -> Json:
        return self.request("GET", "/v1/data-health")

    # ---- Journeys ----

    def journeys(self, *, archived: bool = False) -> Json:
        """Journeys in use, or with ``archived`` those archived or being archived."""
        return self.request("GET", "/v1/journeys", query={"archived": "true" if archived else None})

    def create_journey(self, name: str, graph: Mapping[str, Json]) -> Json:
        return self.request("POST", "/v1/journeys", {"name": name, "graph": graph})

    def save_draft(self, journey_id: str, graph: Mapping[str, Json], expected_revision: int) -> Json:
        body = {"graph": graph, "expected_revision": expected_revision}
        return self.request("PUT", f"/v1/journeys/{_q(journey_id)}/draft", body)

    def validate(self, graph: Mapping[str, Json]) -> Json:
        return self.request("POST", "/v1/journeys/validate", graph)

    def publish(self, journey_id: str) -> Json:
        """Raises :class:`OutreachError` with ``issues`` if it is not valid."""
        return self.request("POST", f"/v1/journeys/{_q(journey_id)}/publish")

    def unpublish(self, journey_id: str) -> Json:
        return self.request("POST", f"/v1/journeys/{_q(journey_id)}/unpublish")

    def archive_journey(self, journey_id: str, *, running: str = "finish", audiences: bool = False) -> Json:
        """Stop entries and archive it once nobody is in it.

        ``running`` is ``finish`` (people inside carry on) or ``cancel``. With
        ``audiences``, audiences no other journey uses are archived too. The
        answer's ``state`` is ``archiving`` or ``archived``.
        """
        body = {"running": running, "audiences": audiences}
        return self.request("POST", f"/v1/journeys/{_q(journey_id)}/archive", body)

    def restore_journey(self, journey_id: str) -> Json:
        """Listed and editable again, still stopped. Its history stays archived."""
        return self.request("POST", f"/v1/journeys/{_q(journey_id)}/restore")

    def archive(self) -> Json:
        """What is archived so far, and what the policy would archive now."""
        return self.request("GET", "/v1/archive")

    def archive_policy(self) -> Json:
        return self.request("GET", "/v1/archive/policy")

    def set_archive_policy(
        self,
        *,
        executions_after_days: Optional[int] = None,
        journeys_after_days: Optional[int] = None,
        audiences_after_days: Optional[int] = None,
        events_after_days: Optional[int] = None,
        delete_history_after_days: Optional[int] = None,
        delete_analytics_after_days: Optional[int] = None,
    ) -> Json:
        """What the hourly sweep archives and deletes, by age in days.

        ``None`` means never. What is deleted cannot be brought back.
        """
        body = {
            k: v
            for k, v in {
                "executions_after_days": executions_after_days,
                "journeys_after_days": journeys_after_days,
                "audiences_after_days": audiences_after_days,
                "events_after_days": events_after_days,
                "delete_history_after_days": delete_history_after_days,
                "delete_analytics_after_days": delete_analytics_after_days,
            }.items()
            if v is not None
        }
        return self.request("PUT", "/v1/archive/policy", body)

    def trigger(
        self, journey_id: str, customer_id: str, entry_key: str, variables: Optional[Mapping[str, Json]] = None
    ) -> Json:
        """Start a journey. Repeating the same ``entry_key`` starts it once."""
        body = {"customer_id": customer_id, "entry_key": entry_key, "vars": dict(variables or {})}
        return self.request("POST", f"/v1/journeys/{_q(journey_id)}/trigger", body, retry=True)

    def journey_hook(self, journey_id: str) -> Json:
        """A new secret address that starts this journey when posted to.

        The answer's ``path`` is the only time the secret is shown; making a
        new one stops the old one working.
        """
        return self.request("POST", f"/v1/journeys/{_q(journey_id)}/hook")

    def remove_journey_hook(self, journey_id: str) -> None:
        self.request("DELETE", f"/v1/journeys/{_q(journey_id)}/hook")

    def start_by_hook(self, path: str, body: Mapping[str, Json], idempotency_key: Optional[str] = None) -> Json:
        """Post to a journey's own address, as another system would. Needs no key."""
        headers = {"idempotency-key": idempotency_key} if idempotency_key else None
        return self.request("POST", path, dict(body), headers=headers, retry=idempotency_key is not None)

    def schedule(self, journey_id: str) -> Json:
        """When a scheduled journey next runs, and how many it has started."""
        return self.request("GET", f"/v1/journeys/{_q(journey_id)}/schedule")

    def executions(
        self,
        *,
        journey_id: Optional[str] = None,
        customer_id: Optional[str] = None,
        status: Optional[str] = None,
        limit: int = 100,
        archived: bool = False,
    ) -> Json:
        """With ``archived``, finished runs moved to the archive."""
        query = {"journey_id": journey_id, "customer_id": customer_id, "status": status, "limit": limit,
                 "archived": "true" if archived else None}
        return self.request("GET", "/v1/executions", query=query)

    def execution(self, execution_id: str) -> Json:
        """Every step, decision and message of one customer's journey."""
        return self.request("GET", f"/v1/executions/{_q(execution_id)}")

    def control(self, execution_id: str, action: str) -> Json:
        """``action``: pause, resume, cancel or retry."""
        return self.request("POST", f"/v1/executions/{_q(execution_id)}/{_q(action)}")

    # ---- Analytics ----

    def report(self, name: str, **params: Json) -> Json:
        """One analytics report, such as ``overview``, ``journeys``, ``steps``,
        ``funnel``, ``attribution`` or ``experiment``. Parameters are as in
        docs/API.md: ``goal``, ``from_``, ``to``, ``journey_id``, ``by`` and the
        report's own. Times may be datetimes."""
        query = {("from" if k == "from_" else k): (_time(v) if isinstance(v, datetime) else v) for k, v in params.items()}
        return self.request("GET", f"/v1/analytics/{_q(name)}", query=query)

    def best_time(
        self,
        customer_id: str,
        timezone: Optional[str] = None,
        within_hours: Optional[int] = None,
        days: Optional[str] = None,
        *,
        goal: Optional[str] = None,
        channel: Optional[str] = None,
    ) -> Json:
        """When this customer usually reacts, by hour on weekdays and at
        weekends, and when a ``best_time`` wait starting now would send.
        ``days`` is ``any``, ``weekdays`` or ``weekends``, and ``goal``
        ``any``, ``read``, ``click`` or ``reply``."""
        query = {"timezone": timezone, "within_hours": within_hours, "days": days, "goal": goal, "channel": channel}
        return self.request("GET", f"/v1/customers/{_q(customer_id)}/best-time", query=query)

    # ---- Templates and delivery ----

    def save_template(
        self,
        key: str,
        channel: str,
        body: str,
        *,
        subject: Optional[str] = None,
        text: Optional[str] = None,
        link: Optional[str] = None,
    ) -> Json:
        """Save a Liquid template as a new version."""
        content = {"channel": channel, "subject": subject, "body": body, "text": text, "link": link}
        return self.request("PUT", f"/v1/templates/{_q(key)}", content)

    def templates(self) -> Json:
        return self.request("GET", "/v1/templates")

    def preview_template(self, template: Mapping[str, Json], **data: Json) -> Json:
        """Render without saving. ``data``: profile, event, vars."""
        return self.request("POST", "/v1/templates/preview", {"template": template, **data})

    def set_email_provider(self, provider: str, sender: str, **settings: Json) -> Json:
        """``provider``: sendgrid, postmark, mailgun, resend or smtp."""
        return self.request("PUT", "/v1/email-provider", {"provider": provider, "from": sender, **settings})

    def suppressions(self, limit: int = 100) -> Json:
        """Who gets no email because it bounced or they complained, newest first."""
        return self.request("GET", f"/v1/suppressions?limit={int(limit)}")

    def suppress(self, addresses: Iterable[str], reason: str) -> int:
        """Add addresses, such as an earlier provider's list. ``reason``: bounced or complained."""
        body = {"addresses": list(addresses), "reason": reason}
        return self.request("POST", "/v1/suppressions", body, retry=True)["added"]

    def unsuppress(self, addresses: Iterable[str]) -> int:
        """Let these addresses have email again."""
        return self.request("POST", "/v1/suppressions/remove", {"addresses": list(addresses)}, retry=True)["removed"]

    def client_token(self, customer_id: str) -> Json:
        """A one-hour token for the push SDK of this signed-in customer."""
        return self.request("POST", "/v1/push/client-tokens", {"customer_id": customer_id})

    # ---- WhatsApp, conversations and campaigns ----

    def whatsapp(self) -> Json:
        """The number, what is wrong with it, and the webhook's path."""
        return self.request("GET", "/v1/channels/whatsapp")

    def set_whatsapp(
        self,
        phone_number_id: str,
        waba_id: str,
        *,
        token_env: Optional[str] = None,
        app_secret_env: Optional[str] = None,
        verify_token_env: Optional[str] = None,
        another: bool = False,
        **settings: Json,
    ) -> Json:
        """Connect a number, or change its settings.

        The ``_env`` values name environment variables of the server, never
        secrets. Leave them out only for a number connected on a page.
        ``another`` adds it beside the main number.
        """
        names = {"token_env": token_env, "app_secret_env": app_secret_env, "verify_token_env": verify_token_env}
        body = {"phone_number_id": phone_number_id, "waba_id": waba_id, **settings}
        body.update({k: v for k, v in names.items() if v is not None})
        if another:
            return self.request("POST", "/v1/channels/whatsapp/numbers", body)
        return self.request("PUT", "/v1/channels/whatsapp", body)

    def whatsapp_numbers(self) -> Json:
        return self.request("GET", "/v1/channels/whatsapp/numbers")

    def whatsapp_signup_link(self, **options: Json) -> Json:
        """A page on which a business connects its own number. ``options``: another, phone_app, hours, settings."""
        return self.request("POST", "/v1/channels/whatsapp/signup", options)

    def create_whatsapp_template(self, draft: Mapping[str, Json]) -> Json:
        """Write a template and send it to Meta for approval."""
        return self.request("POST", "/v1/channels/whatsapp/templates", draft)

    def sync_whatsapp_templates(self) -> int:
        """Fetch the templates and their approval from Meta."""
        return self.request("POST", "/v1/channels/whatsapp/templates/sync")["templates"]

    def whatsapp_templates(self) -> Json:
        return self.request("GET", "/v1/channels/whatsapp/templates")

    def connect_whatsapp_template(
        self,
        key: str,
        name: str,
        language: str,
        *,
        body: Optional[Mapping[str, str]] = None,
        header: Optional[str] = None,
        buttons: Optional[Mapping[str, str]] = None,
    ) -> Json:
        """Make Meta's template ``name`` usable in journeys as ``key``. Values are Liquid."""
        binding = {"name": name, "language": language, "body": body or {}, "header": header, "buttons": buttons or {}}
        return self.request("PUT", f"/v1/channels/whatsapp/templates/{_q(key)}", binding)

    def conversations(self, **filters: Json) -> Json:
        """``filters``: status, assigned_to, customer_id, q, unread, handover, number, channel, party, before, limit."""
        return self.request("GET", "/v1/conversations", query=filters)

    def conversation_messages(self, conversation_id: str, *, before: Optional[str] = None, limit: int = 50) -> Json:
        """Newest first. ``before`` is the id of the oldest message already seen."""
        path = f"/v1/conversations/{_q(conversation_id)}/messages"
        return self.request("GET", path, query={"before": before, "limit": limit})

    def reply(
        self,
        conversation_id: str,
        content: Union[str, Mapping[str, Json]],
        *,
        send_at: Optional[Time] = None,
        idempotency_key: Optional[str] = None,
    ) -> Json:
        """Answer with text, or with any content the API takes. Repeats of one key send one message."""
        body: dict = {"content": {"type": "text", "body": content} if isinstance(content, str) else content}
        if send_at is not None:
            body["send_at"] = _time(send_at)
        headers = {"idempotency-key": idempotency_key or str(uuid.uuid4())}
        return self.request("POST", f"/v1/conversations/{_q(conversation_id)}/messages", body, headers=headers, retry=True)

    def cancel_reply(self, conversation_id: str, message_id: str) -> None:
        """Take back an answer that has not gone yet."""
        self.request("DELETE", f"/v1/conversations/{_q(conversation_id)}/messages/{_q(message_id)}")

    def hand_over(self, conversation_id: str, reason: str, *, to: str = "inbox") -> None:
        """Ask for a person. ``to``: inbox, or sales for a task in Squid-CRM."""
        self.request("POST", f"/v1/conversations/{_q(conversation_id)}/handover", {"reason": reason, "to": to})

    def message_outcomes(self, after: Optional[str] = None, limit: int = 500) -> Json:
        """What became of messages, oldest first. Go on with the ``cursor`` of the last answer."""
        return self.request("GET", "/v1/message-outcomes", query={"after": after, "limit": limit})

    # ---- Other channels and agents ----

    def channels(self) -> Json:
        return self.request("GET", "/v1/channels/accounts")

    def add_channel(self, channel: str, name: str, address: str, **settings: Json) -> Json:
        """``channel``: web_chat, slack, teams, instagram or tiktok."""
        return self.request("POST", "/v1/channels/accounts", {"channel": channel, "name": name, "address": address, **settings})

    def agents(self) -> Json:
        return self.request("GET", "/v1/agents")

    def register_agent(self, key: str, name: str, protocol: str, url: str, **settings: Json) -> Json:
        """``protocol``: a2a, mcp, langgraph, crewai, chat_completions, http or lookup."""
        return self.request("PUT", f"/v1/agents/{_q(key)}", {"name": name, "protocol": protocol, "url": url, **settings})

    def ask_agent(self, key: str, question: str) -> Json:
        """Try an agent. Returns a task; see :meth:`agent_task`."""
        return self.request("POST", f"/v1/agents/{_q(key)}/ask", {"question": question})

    def agent_task(self, task_id: str) -> Json:
        return self.request("GET", f"/v1/agent-tasks/{_q(task_id)}")

    def usage(self) -> Json:
        """What was used, by month."""
        return self.request("GET", "/v1/usage")

    # ---- After an outage ----

    def backlog(self) -> Json:
        """What still waits and why, and what gave up."""
        return self.request("GET", "/v1/backlog")

    def retry_runs(self, journey_id: Optional[str] = None) -> Json:
        """Start failed runs again from the step where they stopped."""
        return self.request("POST", "/v1/executions/retry", {"journey_id": journey_id})

    def resend(
        self,
        *,
        message_ids: Iterable[str] = (),
        journey_id: Optional[str] = None,
        statuses: Optional[Iterable[str]] = None,
        may_arrive_twice: bool = False,
    ) -> Json:
        """Queue messages again that expired, or that have one of ``statuses``.

        ``unknown`` ones may have arrived, so they need ``may_arrive_twice``.
        """
        body: dict = {"message_ids": list(message_ids), "journey_id": journey_id, "may_arrive_twice": may_arrive_twice}
        if statuses is not None:
            body["statuses"] = list(statuses)
        return self.request("POST", "/v1/messages/resend", body)

    # ---- Campaigns ----

    def campaigns(self) -> Json:
        return self.request("GET", "/v1/campaigns")

    def campaign(self, campaign_id: str) -> Json:
        """One campaign with its results."""
        return self.request("GET", f"/v1/campaigns/{_q(campaign_id)}")

    def check_campaign(self, campaign: Mapping[str, Json]) -> Json:
        """What is wrong with it, and how many people it is for. Sends nothing."""
        return self.request("POST", "/v1/campaigns/check", campaign, retry=True)

    def create_campaign(self, campaign: Mapping[str, Json], *, idempotency_key: Optional[str] = None) -> Json:
        """Start or schedule a campaign. Repeats of one key make one campaign."""
        headers = {"idempotency-key": idempotency_key or str(uuid.uuid4())}
        return self.request("POST", "/v1/campaigns", campaign, headers=headers, retry=True)

    def control_campaign(self, campaign_id: str, action: str) -> Json:
        """``action``: pause, resume or cancel."""
        return self.request("POST", f"/v1/campaigns/{_q(campaign_id)}/{_q(action)}")

    def proposals(self, *, status: Optional[str] = "pending") -> Json:
        """What agents want to do and a person has to decide."""
        return self.request("GET", "/v1/proposals", query={"status": status})

    def decide(self, proposal_id: str, approve: bool) -> Json:
        return self.request("POST", f"/v1/proposals/{_q(proposal_id)}/{'approve' if approve else 'reject'}")

    # ---- Customers, when PyCustomerHub is not used ----

    def update_customer(
        self,
        customer_id: str,
        profile: Optional[Mapping[str, Json]] = None,
        *,
        marketing: Optional[Mapping[str, bool]] = None,
        source: Optional[str] = None,
        changed_at: Optional[Time] = None,
        decided_at: Optional[Time] = None,
    ) -> Json:
        """Create or change a customer.

        ``profile`` is merged by top-level key; ``None`` removes a key. With
        ``changed_at``, a change older than the last one is ignored.
        ``marketing`` is permission by channel, such as ``{"push": True}``, and
        ``source`` says where the person gave it.
        """
        body: dict = {"marketing": dict(marketing or {}), "source": source}
        body.update(changed_at=_time(changed_at), decided_at=_time(decided_at))
        if profile is not None:
            body["profile"] = dict(profile)
        return self.request("PATCH", f"/v1/customers/{_q(customer_id)}", body, retry=True)

    def link_customer(self, customer_id: str, other_id: str) -> None:
        """``other_id`` is the same person. What is known of them goes to ``customer_id``."""
        self.request("PUT", f"/v1/customers/{_q(customer_id)}/aliases/{_q(other_id)}")

    def customer(self, customer_id: str) -> Json:
        """Profile and marketing permissions."""
        return self.request("GET", f"/v1/customers/{_q(customer_id)}")

    def load_squid_crm_people(self, squid_url: str, squid_token: str) -> int:
        """First load from Squid-CRM, whose webhooks only send changes.

        Set up the webhook first. Starts no journeys, and gives nobody
        permission to be messaged. Safe to repeat. Returns how many were read.
        """
        crm = Client(squid_url, squid_token, timeout=self.timeout, retries=self.retries)
        cursor, count = None, 0
        while True:
            page = crm.request("GET", "/rest/people", query={"limit": 60, "starting_after": cursor})
            for person in page["data"]["people"]:
                name, emails, phones = (person.get(k) or {} for k in ("name", "emails", "phones"))
                contact = {"email": emails.get("primaryEmail"), "phone": phones.get("primaryPhoneNumber")}
                who = {"first_name": name.get("firstName"), "last_name": name.get("lastName")}
                work = {"job_title": person.get("jobTitle"), "company_id": person.get("companyId")}
                mixins = {"core/contact@1.0": contact, "core/person@1.0": who, "squid/person@1.0": work}
                profile = {k: {f: v for f, v in m.items() if v} or None for k, m in mixins.items()}
                try:
                    self.update_customer(person["id"], profile, changed_at=person["updatedAt"])
                except OutreachError as e:
                    if e.status != 410:  # erased here, and stays so
                        raise
                count += 1
            info = page["pageInfo"]
            if not info.get("hasNextPage"):
                return count
            cursor = info["endCursor"]

    # ---- Consent and privacy ----

    def set_consent(self, customer_id: str, record: Mapping[str, Json]) -> Json:
        """Store a PyConsent ``consent.v1`` record for this customer."""
        return self.request("PUT", f"/v1/customers/{_q(customer_id)}/consent", record, retry=True)

    def link_consent_subject(self, subject_id: str, customer_id: str) -> Json:
        """Say which customer the consent platform's ``subject_id`` is."""
        return self.request("PUT", f"/v1/consent/subjects/{_q(subject_id)}", {"customer_id": customer_id}, retry=True)

    def privacy(self, customer_id: str) -> Json:
        """Consent records, restrictions, and what may be sent, by channel."""
        return self.request("GET", f"/v1/customers/{_q(customer_id)}/privacy")

    def restrict(self, customer_id: str, scope: str = "all") -> None:
        """``all`` stops all processing, ``direct_marketing`` only marketing."""
        self.request("PUT", f"/v1/customers/{_q(customer_id)}/restrictions/{_q(scope)}", retry=True)

    def lift_restriction(self, customer_id: str, scope: str = "all") -> None:
        self.request("DELETE", f"/v1/customers/{_q(customer_id)}/restrictions/{_q(scope)}")

    def erase_customer(self, customer_id: str) -> Json:
        """Delete everything about this customer, and ignore later data."""
        return self.request("DELETE", f"/v1/customers/{_q(customer_id)}")

    def lift_erasure(self, customer_id: str) -> None:
        """Accept data again for someone who was erased and came back."""
        self.request("DELETE", f"/v1/customers/{_q(customer_id)}/erasure")

    # ---- Sandboxes ----

    def create_sandbox(self, name: str) -> Json:
        return self.request("POST", "/v1/sandboxes", {"name": name})

    def sandboxes(self) -> Json:
        return self.request("GET", "/v1/sandboxes")

    def delete_sandbox(self, sandbox_id: str) -> None:
        self.request("DELETE", f"/v1/sandboxes/{_q(sandbox_id)}")

    def add_test_customer(
        self,
        sandbox_id: str,
        customer_id: str,
        profile: Optional[Mapping[str, Json]] = None,
        opted_out: Iterable[str] = (),
    ) -> None:
        body = {"customer_id": customer_id, "profile": dict(profile or {}), "opted_out": list(opted_out)}
        self.request("POST", f"/v1/sandboxes/{_q(sandbox_id)}/customers", body)

    def copy_to_sandbox(self, sandbox_id: str, journey_id: str) -> Json:
        return self.request("POST", f"/v1/sandboxes/{_q(sandbox_id)}/copy-journey", {"journey_id": journey_id})

    def advance(self, sandbox_id: str, seconds: int = 0) -> Json:
        """Move the sandbox's clock forward, running what falls due."""
        return self.request("POST", f"/v1/sandboxes/{_q(sandbox_id)}/advance", {"seconds": seconds})

    def promote(
        self, sandbox_id: str, journey_id: str, *, skip_rehearsal: bool = False, overwrite: bool = False
    ) -> Json:
        """Publish to live exactly what was rehearsed."""
        body = {"journey_id": journey_id, "skip_rehearsal": skip_rehearsal, "overwrite": overwrite}
        return self.request("POST", f"/v1/sandboxes/{_q(sandbox_id)}/promote", body)


def _q(part: str) -> str:
    return urllib.parse.quote(str(part), safe="")
