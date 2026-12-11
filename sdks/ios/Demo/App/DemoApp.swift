import PyOutreachPush
import SwiftUI
import UserNotifications

/// Shows what the SDK does. Launch it with
/// `-clientToken <token from /v1/push/client-tokens>`; a real app asks its own
/// backend for that.
@main
struct DemoApp: App {
    @UIApplicationDelegateAdaptor(Delegate.self) var delegate
    var body: some Scene {
        WindowGroup {
            VStack(spacing: 16) {
                Text("PyOutreach demo").font(.title)
                Text(delegate.status).accessibilityIdentifier("status")
                Text(delegate.message).accessibilityIdentifier("message")
            }
            .multilineTextAlignment(.center)
            .padding()
        }
    }
}

@MainActor
final class Delegate: NSObject, UIApplicationDelegate, ObservableObject, UNUserNotificationCenterDelegate {
    @Published var status = "Starting"
    @Published var message = "No notification yet"

    private let push = PyOutreachPush(
        url: URL(string: Bundle.main.object(forInfoDictionaryKey: "PyOutreachURL") as! String)!
    ) { UserDefaults.standard.string(forKey: "clientToken") ?? "" }

    func application(_ app: UIApplication, didFinishLaunchingWithOptions _: [UIApplication.LaunchOptionsKey: Any]?) -> Bool {
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        Task {
            let granted = (try? await center.requestAuthorization(options: [.alert, .sound])) ?? false
            status = granted ? "Notifications allowed" : "Notifications refused"
            if granted { app.registerForRemoteNotifications() }
        }
        return true
    }

    func application(_: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken token: Data) {
        Task {
            do {
                try await push.register(deviceToken: token)
                status = "Registered"
            } catch {
                status = "\(error)"
            }
        }
    }

    func application(_: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {
        status = "No device token: \(error.localizedDescription)"
    }

    nonisolated func userNotificationCenter(
        _: UNUserNotificationCenter, willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        let received = PyOutreachPush.Message(userInfo: notification.request.content.userInfo)
        await MainActor.run { message = received.map { "Received: \($0.title)" } ?? "Not from PyOutreach" }
        return [.banner, .list, .sound]
    }

    nonisolated func userNotificationCenter(_: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        let opened = await push.opened(response.notification.request.content.userInfo)
        await MainActor.run { message = opened.map { "Opened: \($0.title)" } ?? "Not from PyOutreach" }
    }
}
