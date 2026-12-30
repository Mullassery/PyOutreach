import Foundation
#if canImport(UserNotifications)
import UserNotifications
#endif

/// Push notifications from PyOutreach.
///
/// 1. After sign-in, ask permission and register for remote notifications.
/// 2. Pass the token to ``register(deviceToken:)``.
/// 3. In `userNotificationCenter(_:didReceive:)`, call ``opened(_:)``.
/// 4. Add a Notification Service Extension that subclasses
///    ``PyOutreachNotificationService``, so that a push is reported as
///    displayed even when the app is not running.
public final class PyOutreachPush: @unchecked Sendable {
    public struct Failure: Error, CustomStringConvertible {
        public let status: Int
        public let description: String
    }

    private let url: URL
    private let token: @Sendable () async throws -> String
    private let session: URLSession

    /// - Parameter token: asks your own backend for this signed-in user's
    ///   token, which it gets from `/v1/push/client-tokens`. Never put a
    ///   PyOutreach API key in an app.
    public init(url: URL, session: URLSession = .shared, token: @escaping @Sendable () async throws -> String) {
        self.url = url
        self.session = session
        self.token = token
    }

    /// Call at every launch after sign-in: Apple may change the token.
    public func register(deviceToken: Data) async throws {
        try await device("PUT", deviceToken)
        await Self.flush(url, session)
    }

    /// Call on sign-out, before your session ends.
    public func unregister(deviceToken: Data) async throws {
        try await device("DELETE", deviceToken)
    }

    private func device(_ method: String, _ deviceToken: Data) async throws {
        let hex = deviceToken.map { String(format: "%02x", $0) }.joined()
        let body = ["platform": "ios", "token": hex]
        try await Self.send(method, url.appendingPathComponent("v1/client/device"), body, try await token(), session)
    }

    /// What a PyOutreach push carries. `nil` for anyone else's notification.
    public struct Message: Sendable, Equatable {
        public let id: String
        public let title: String
        public let body: String
        public let link: URL?
        let receipt: String

        public init?(userInfo: [AnyHashable: Any]) {
            guard let data = userInfo["pyoutreach"] as? [String: Any],
                let id = data["message_id"] as? String, let receipt = data["receipt"] as? String
            else { return nil }
            self.id = id
            self.receipt = receipt
            title = data["title"] as? String ?? ""
            body = data["body"] as? String ?? ""
            link = (data["link"] as? String).flatMap { $0.isEmpty ? nil : URL(string: $0) }
        }
    }

    /// Report that the notification was tapped. Returns the message so the
    /// app can open its link.
    @discardableResult
    public func opened(_ userInfo: [AnyHashable: Any]) async -> Message? {
        await Self.report("clicked", userInfo, url, session)
    }

    @discardableResult
    static func report(_ kind: String, _ userInfo: [AnyHashable: Any], _ url: URL, _ session: URLSession) async -> Message? {
        guard let message = Message(userInfo: userInfo) else { return nil }
        // Kept until PyOutreach has it. It never disturbs the notification,
        // and reporting something twice counts once.
        Unsent.add("\(kind) \(message.receipt)")
        await flush(url, session)
        return message
    }

    /// Sends the reports that could not be sent before.
    static func flush(_ url: URL, _ session: URLSession) async {
        for entry in Unsent.all().suffix(20) {
            let parts = entry.split(separator: " ", maxSplits: 1).map(String.init)
            if parts.count == 2 {
                do {
                    try await send(
                        "POST", url.appendingPathComponent("v1/client/receipts"), ["receipt": parts[1], "kind": parts[0]], nil, session)
                } catch let refused as Failure where (400..<500).contains(refused.status) && ![408, 429].contains(refused.status) {
                    // It will never be taken.
                } catch {
                    return
                }
            }
            Unsent.remove(entry)
        }
    }

    /// The app and its extension each keep their own.
    enum Unsent {
        static let key = "PyOutreachUnsentReports"
        private static let lock = NSLock()

        static func all() -> [String] { lock.withLock { read() } }
        static func add(_ entry: String) {
            lock.withLock { write(Array((read().filter { $0 != entry } + [entry]).suffix(100))) }
        }
        static func remove(_ entry: String) { lock.withLock { write(read().filter { $0 != entry }) } }

        private static func read() -> [String] { UserDefaults.standard.stringArray(forKey: key) ?? [] }
        private static func write(_ entries: [String]) { UserDefaults.standard.set(entries, forKey: key) }
    }

    private static func send(_ method: String, _ url: URL, _ body: [String: String], _ token: String?, _ session: URLSession) async throws {
        var request = URLRequest(url: url, timeoutInterval: 10)
        request.httpMethod = method
        request.setValue("application/json", forHTTPHeaderField: "content-type")
        if let token { request.setValue("Bearer \(token)", forHTTPHeaderField: "authorization") }
        request.httpBody = try JSONEncoder().encode(body)
        let (data, response) = try await session.data(for: request)
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(status) else {
            let reply = try? JSONDecoder().decode([String: String].self, from: data)
            throw Failure(status: status, description: "PyOutreach: \(reply?["error"] ?? "HTTP \(status)")")
        }
    }
}

#if canImport(UserNotifications)
/// Base class for your Notification Service Extension. Set `PyOutreachURL` in
/// the extension's Info.plist to your PyOutreach address.
///
/// iOS runs it just before showing the notification, so "displayed" means the
/// phone received the push and handed it to iOS to show. It does not run for
/// people who turned notifications off.
open class PyOutreachNotificationService: UNNotificationServiceExtension {
    private var deliver: ((UNNotificationContent) -> Void)?
    private var content: UNNotificationContent?
    private let lock = NSLock()

    /// Override to change the notification, for example to add an image.
    open func prepare(_ content: UNNotificationContent) async -> UNNotificationContent { content }

    open override func didReceive(
        _ request: UNNotificationRequest, withContentHandler handler: @escaping (UNNotificationContent) -> Void
    ) {
        lock.lock()
        (deliver, content) = (handler, request.content)
        lock.unlock()
        Task {
            let final = await prepare(request.content)
            if let text = Bundle.main.object(forInfoDictionaryKey: "PyOutreachURL") as? String, let url = URL(string: text) {
                await PyOutreachPush.report("displayed", request.content.userInfo, url, .shared)
            }
            finish(final)
        }
    }

    /// iOS is out of patience: show what there is.
    open override func serviceExtensionTimeWillExpire() { finish(nil) }

    private func finish(_ final: UNNotificationContent?) {
        lock.lock()
        let (handler, shown) = (deliver, final ?? content)
        deliver = nil
        lock.unlock()
        if let handler, let shown { handler(shown) }
    }
}
#endif
