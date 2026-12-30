// Web push and chat for PyOutreach. Copy service-worker.js to your own site, because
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
    registration.active?.postMessage("pyoutreach-flush");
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

const wait = (ms) => new Promise((done) => setTimeout(done, ms));

/** Chat on your page with whoever answers in PyOutreach. It draws nothing. */
export class PyOutreachChat {
  #seen = new Set();
  #next = 0;
  #visitor = null;
  #stopped = true;

  /**
   * @param {object} options
   * @param {string} options.url PyOutreach address
   * @param {string} options.account id of the web chat account
   * @param {() => Promise<string | null>} [options.getToken] the signed-in
   *   user's token, as for push; without it, or for null, they are a visitor
   * @param {(message: object) => void} options.onMessage each message once
   * @param {number} [options.seconds] how often to look for new ones
   */
  constructor({ url, account, getToken = async () => null, onMessage, seconds = 3 }) {
    this.url = `${url.replace(/\/+$/, "")}/v1/client/chat/${encodeURIComponent(account)}`;
    this.store = `pyoutreach-chat-${account}`;
    this.getToken = getToken;
    this.onMessage = onMessage;
    this.seconds = seconds;
  }

  async #token() {
    const known = await this.getToken();
    if (known) return known;
    // Kept, so that a visitor who comes back finds the conversation.
    try { this.#visitor ??= localStorage.getItem(this.store); } catch { /* not allowed to keep anything */ }
    if (this.#visitor) return this.#visitor;
    const response = await fetch(`${this.url}/visitor`, { method: "POST" });
    if (!response.ok) throw new Error(`PyOutreach: HTTP ${response.status}`);
    this.#visitor = (await response.json()).token;
    try { localStorage.setItem(this.store, this.#visitor); } catch { /* then only for this page */ }
    return this.#visitor;
  }

  async #call(method, query = "", body) {
    const response = await fetch(this.url + query, {
      method,
      headers: { authorization: `Bearer ${await this.#token()}`, "content-type": "application/json" },
      body: body && JSON.stringify(body),
    });
    const reply = await response.json().catch(() => ({}));
    if (!response.ok) throw Object.assign(new Error(`PyOutreach: ${reply.error ?? `HTTP ${response.status}`}`), { status: response.status });
    return reply;
  }

  /** Sends it, and tries again for a while when the connection is gone. It arrives once. */
  async send(text) {
    const id = crypto.randomUUID();
    for (let n = 0; ; n++) {
      try {
        await this.#call("POST", "", { text, id });
        break;
      } catch (e) {
        if ((e.status && e.status < 500 && e.status !== 429) || n >= 5) throw e;
        await wait(1000 * 2 ** n);
      }
    }
    // It is sent, so trouble here is only for the next look.
    await this.look().catch(() => {});
  }

  /** Looks for new messages once. */
  async look() {
    const { messages, next } = await this.#call("GET", `?after=${this.#next}`);
    this.#next = next;
    for (const m of messages) {
      if (this.#seen.has(m.id)) continue;
      this.#seen.add(m.id);
      this.onMessage(m);
    }
  }

  /** Shows what was said, and then what comes. */
  async start() {
    if (!this.#stopped) return;
    this.#stopped = false;
    while (!this.#stopped) {
      if (!globalThis.document?.hidden) await this.look().catch(() => {});
      await wait(this.seconds * 1000);
    }
  }

  stop() {
    this.#stopped = true;
  }

  /** Call when somebody signs in or out: the next conversation is another's. */
  forget() {
    this.#visitor = null;
    this.#next = 0;
    this.#seen.clear();
    try { localStorage.removeItem(this.store); } catch { /* nothing was kept */ }
  }
}
