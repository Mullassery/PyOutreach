// Host this file on your own site. It shows PyOutreach notifications and
// reports that they were shown and clicked.
const server = new URL(self.location.href).searchParams.get("url");

async function report(receipt, kind) {
  if (!server || !receipt) return;
  try {
    await fetch(`${server}/v1/client/receipts`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ receipt, kind }),
      keepalive: true,
    });
  } catch {
    // Reporting must never get in the way of the notification itself.
  }
}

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
