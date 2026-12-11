// Web push for PyOutreach. Copy service-worker.js to your own site, because
// browsers only run a service worker from the same origin.

function keyBytes(base64url) {
  const base64 = base64url.replace(/-/g, "+").replace(/_/g, "/");
  return Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
}

const encode = (buffer) => btoa(String.fromCharCode(...new Uint8Array(buffer)))
  .replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");

export function isSupported() {
  return "serviceWorker" in navigator && "PushManager" in globalThis && "Notification" in globalThis;
}

export class PyOutreachPush {
  /**
   * @param {object} options
   * @param {string} options.url PyOutreach address
   * @param {() => Promise<string>} options.getToken asks your own backend for
   *   this signed-in user's token, which it gets from /v1/push/client-tokens
   * @param {string} [options.serviceWorker] where you host service-worker.js
   */
  constructor({ url, getToken, serviceWorker = "/pyoutreach-service-worker.js" }) {
    this.url = url.replace(/\/+$/, "");
    this.getToken = getToken;
    this.serviceWorker = `${serviceWorker}?url=${encodeURIComponent(this.url)}`;
  }

  async #call(method, path, body) {
    const token = await this.getToken();
    const response = await fetch(this.url + path, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!response.ok) {
      const reply = await response.json().catch(() => ({}));
      throw new Error(`PyOutreach: ${reply.error ?? `HTTP ${response.status}`}`);
    }
  }

  static #device(subscription) {
    const key = (name) => encode(subscription.getKey(name));
    return { platform: "web", token: subscription.endpoint, keys: { p256dh: key("p256dh"), auth: key("auth") } };
  }

  /**
   * Call from a click: browsers ignore permission requests that are not.
   * Call it again after each sign-in, which is cheap and keeps the device
   * with the right person.
   * @returns {Promise<boolean>} false if the person said no
   */
  async enable() {
    if (!isSupported()) return false;
    if ((await Notification.requestPermission()) !== "granted") return false;
    const config = await (await fetch(`${this.url}/v1/client/config`)).json();
    if (!config.vapid_public_key) throw new Error("PyOutreach: web push is not set up on the server");
    const registration = await navigator.serviceWorker.register(this.serviceWorker);
    await navigator.serviceWorker.ready;
    let subscription = await registration.pushManager.getSubscription();
    const current = subscription?.options?.applicationServerKey;
    if (subscription && current && encode(current) !== config.vapid_public_key) {
      // The server's key changed, so the old subscription can never work.
      await subscription.unsubscribe();
      subscription = null;
    }
    subscription ??= await registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey: keyBytes(config.vapid_public_key),
    });
    await this.#call("PUT", "/v1/client/device", PyOutreachPush.#device(subscription));
    return true;
  }

  /** Call on sign-out, before your session ends. */
  async disable() {
    const registration = await navigator.serviceWorker.getRegistration(this.serviceWorker);
    const subscription = await registration?.pushManager.getSubscription();
    if (!subscription) return;
    await this.#call("DELETE", "/v1/client/device", PyOutreachPush.#device(subscription));
    await subscription.unsubscribe();
  }
}
