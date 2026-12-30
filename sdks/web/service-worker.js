// Host this file on your own site. It shows PyOutreach notifications and
// reports that they were shown and clicked.
const server = new URL(self.location.href).searchParams.get("url");

// Reports that could not be sent wait here, as the names of empty entries.
const UNSENT = "pyoutreach-unsent";
const place = "https://pyoutreach.invalid/";
const store = () => (globalThis.caches ? caches.open(UNSENT) : null);

/** False if it is worth trying again later. */
async function send(receipt, kind) {
  try {
    const response = await fetch(`${server}/v1/client/receipts`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ receipt, kind }),
      keepalive: true,
    });
    const status = response?.status ?? 204;
    return status < 500 && status !== 408 && status !== 429;
  } catch {
    return false;
  }
}

async function flush() {
  const unsent = await store();
  for (const request of ((await unsent?.keys()) ?? []).slice(-20)) {
    const [kind, receipt] = request.url.slice(place.length).split("/").map(decodeURIComponent);
    if (!(await send(receipt, kind))) return;
    await unsent.delete(request);
  }
}

// Reporting must never get in the way of the notification itself. Reporting
// something twice counts once.
async function report(receipt, kind) {
  if (!server || !receipt) return;
  try {
    const unsent = await store();
    if (!unsent) return void (await send(receipt, kind));
    await unsent.put(`${place}${kind}/${encodeURIComponent(receipt)}`, new Response(""));
    await flush();
  } catch {
    await send(receipt, kind);
  }
}

// From enable(): someone is here, and probably online.
self.addEventListener("message", (event) => {
  if (event.data === "pyoutreach-flush" && server) event.waitUntil(flush().catch(() => {}));
});

self.addEventListener("push", (event) => {
  let data;
  try {
    data = event.data?.json();
  } catch {
    return;
  }
  // Another sender may share this service worker.
  if (!data?.receipt) return;
  event.waitUntil(
    self.registration
      // The tag makes a repeat replace the first instead of showing twice.
      .showNotification(data.title, { body: data.body, tag: data.message_id, data })
      .then(() => report(data.receipt, "displayed")),
  );
});

self.addEventListener("notificationclick", (event) => {
  const data = event.notification.data;
  if (!data?.receipt) return;
  event.notification.close();
  // Only web addresses: the link came over the network.
  const link = /^https:\/\//.test(data.link ?? "") ? data.link : "/";
  event.waitUntil(Promise.all([report(data.receipt, "clicked"), self.clients.openWindow(link)]));
});
