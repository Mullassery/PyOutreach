# Push notifications

1. Set `PYOUTREACH_CLIENT_SECRET` to at least 32 random characters, and configure the platforms below.
2. When a signed-in user opens your app or site, your own backend calls `POST /v1/push/client-tokens` with `{"customer_id"}` and passes the token on. It lasts an hour. Never put an API key in an app.
3. The SDK registers the device, shows notifications, and reports `displayed` and `clicked`.

Those reports become `push.displayed` and `push.clicked` events that a journey can wait for, so a journey can fall back to email when a push was not seen. `GET /v1/executions/:id` shows each device.

| Platform | Server settings | SDK |
|---|---|---|
| Web | `pyoutreach vapid-keys` prints `PYOUTREACH_VAPID_PRIVATE_KEY`; also set `PYOUTREACH_VAPID_SUBJECT` | [sdks/web](../sdks/web) |
| Android | `PYOUTREACH_FCM_KEY_FILE`: a Firebase service account file | [sdks/android](../sdks/android) |
| iOS | `PYOUTREACH_APNS_KEY_FILE`, `_KEY_ID`, `_TEAM_ID`, `_TOPIC`; `_SANDBOX=1` for development builds | [sdks/ios](../sdks/ios) |

## Web

Copy `service-worker.js` to your site as `/pyoutreach-service-worker.js`, then from a click:

```js
import { PyOutreachPush } from "pyoutreach-web";
const push = new PyOutreachPush({ url: "https://outreach.example", getToken: () => fetch("/my/push-token").then((r) => r.text()) });
await push.enable();   // again after each sign-in
await push.disable();  // on sign-out
```

## Android

In `Application.onCreate`:

```kotlin
PyOutreachPush.configure("https://outreach.example", R.drawable.ic_notification) { myBackend.pushToken() }
```

After sign-in, ask for `POST_NOTIFICATIONS` (Android 13 and later) and call `PyOutreachPush.register()`. Call `unregister()` on sign-out. If you already have a `FirebaseMessagingService`, call `PyOutreachPush.handle(this, message.data)` from it.

## iOS

```swift
let push = PyOutreachPush(url: URL(string: "https://outreach.example")!) { try await myBackend.pushToken() }
// didRegisterForRemoteNotificationsWithDeviceToken:
try await push.register(deviceToken: token)
// userNotificationCenter(_:didReceive:):
let message = await push.opened(response.notification.request.content.userInfo)
```

For `displayed` reports, add a Notification Service Extension whose class is `final class NotificationService: PyOutreachNotificationService {}`, with `PyOutreachURL` in its Info.plist. [sdks/ios/Demo](../sdks/ios/Demo) is a complete example (`xcodegen generate`).

"Displayed" on iOS means the phone received the push and handed it to iOS to show.
