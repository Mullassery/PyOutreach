"""PyOutreach: self-hosted customer journey orchestration.

Installing this package gives you the server and worker (the ``pyoutreach``
command) and this client::

    from pyoutreach import Client

    outreach = Client("http://127.0.0.1:8088", api_key="...")
    outreach.send_event("order.placed", customer_id="...", data={"total": 42})
"""

from ._client import Client, OutreachError

__all__ = ["Client", "OutreachError"]
