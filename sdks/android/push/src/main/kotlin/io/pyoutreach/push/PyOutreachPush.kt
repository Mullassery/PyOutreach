package io.pyoutreach.push

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import com.google.firebase.FirebaseApp
import com.google.firebase.messaging.FirebaseMessaging
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

/**
 * Push notifications from PyOutreach.
 *
 * Call [configure] in `Application.onCreate`, so it is ready when a push
 * starts the app. After sign-in, ask for the notification permission (Android
 * 13 and later) and call [register]. Call [unregister] on sign-out.
 */
object PyOutreachPush {
    internal const val TAG = "PyOutreachPush"
    private const val CHANNEL = "pyoutreach"

    /** Returns your signed-in user's token from your own backend, which gets
     * it from `/v1/push/client-tokens`; null when nobody is signed in. Runs on
     * a background thread. Never put a PyOutreach API key in an app. */
    fun interface TokenProvider {
        fun token(): String?
    }

    private class Config(val url: String, val icon: Int, val channelName: String, val tokens: TokenProvider)

    @Volatile private var config: Config? = null
    internal val background = Executors.newSingleThreadExecutor()

    /** @param icon a white-on-transparent drawable for the status bar */
    @JvmStatic
    @JvmOverloads
    fun configure(url: String, icon: Int, channelName: String = "Notifications", tokens: TokenProvider) {
        config = Config(url.trimEnd('/'), icon, channelName, tokens)
    }

    /** Call at every launch after sign-in. [done] gets null, or what failed. */
    @JvmStatic
    @JvmOverloads
    fun register(done: (Exception?) -> Unit = {}) = withDevice("PUT", done)

    /** Call on sign-out, before your session ends. */
    @JvmStatic
    @JvmOverloads
    fun unregister(done: (Exception?) -> Unit = {}) = withDevice("DELETE", done)

    private fun withDevice(method: String, done: (Exception?) -> Unit) {
        FirebaseMessaging.getInstance().token.addOnCompleteListener(background) { task ->
            done(
                try {
                    if (task.isSuccessful) device(method, task.result) else throw IOException("no FCM token", task.exception)
                    flush(FirebaseApp.getInstance().applicationContext)
                    null
                } catch (e: Exception) {
                    e
                },
            )
        }
    }

    /** Blocking. */
    internal fun device(method: String, fcmToken: String) {
        val c = checkNotNull(config) { "call PyOutreachPush.configure first" }
        val token = c.tokens.token() ?: throw IOException("nobody is signed in")
        call(method, "${c.url}/v1/client/device", token, mapOf("platform" to "android", "token" to fcmToken))
    }

    private class Refused(val status: Int) : IOException("PyOutreach answered HTTP $status")

    private const val UNSENT = "unsent"
    private fun store(context: Context) =
        context.applicationContext.getSharedPreferences("io.pyoutreach.push", Context.MODE_PRIVATE)

    /** Blocking. Kept until PyOutreach has it; reporting twice counts once. */
    @Synchronized
    internal fun report(context: Context, receipt: String, kind: String) {
        val waiting = unsent(context).filter { it != "$kind $receipt" } + "$kind $receipt"
        store(context).edit().putString(UNSENT, waiting.takeLast(100).joinToString("\n")).commit()
        flush(context)
    }

    private fun unsent(context: Context): List<String> =
        store(context).getString(UNSENT, null).orEmpty().split("\n").filter { it.isNotEmpty() }

    /** Blocking. Sends the reports that could not be sent before. */
    @Synchronized
    internal fun flush(context: Context) {
        val c = config ?: return Unit.also { Log.w(TAG, "not configured, so nothing was reported yet") }
        for (entry in unsent(context).takeLast(20)) {
            val (kind, receipt) = entry.split(" ", limit = 2)
            try {
                call("POST", "${c.url}/v1/client/receipts", null, mapOf("receipt" to receipt, "kind" to kind))
            } catch (e: IOException) {
                val never = e is Refused && e.status in 400..499 && e.status != 408 && e.status != 429
                if (!never) return Unit.also { Log.w(TAG, "'$kind' is reported later: ${e.message}") }
            }
            store(context).edit().putString(UNSENT, (unsent(context) - entry).joinToString("\n")).commit()
        }
    }

    private fun call(method: String, url: String, token: String?, body: Map<String, String>) {
        val connection = URL(url).openConnection() as HttpURLConnection
        try {
            connection.requestMethod = method
            connection.connectTimeout = 5_000
            connection.readTimeout = 5_000
            connection.doOutput = true
            connection.setRequestProperty("content-type", "application/json")
            token?.let { connection.setRequestProperty("authorization", "Bearer $it") }
            connection.outputStream.use { it.write(JSONObject(body).toString().toByteArray()) }
            val status = connection.responseCode
            if (status !in 200..299) throw Refused(status)
        } finally {
            connection.disconnect()
        }
    }

    /**
     * Shows a PyOutreach push and reports it displayed. Returns false if the
     * push is someone else's. Blocking. Only needed if your app already has
     * its own FirebaseMessagingService; call this from `onMessageReceived`.
     */
    @JvmStatic
    fun handle(context: Context, data: Map<String, String>): Boolean {
        val receipt = data["receipt"] ?: return false
        val id = data["message_id"] ?: return false
        val c = config ?: return true.also { Log.e(TAG, "a push was dropped: call configure in Application.onCreate") }
        val manager = NotificationManagerCompat.from(context)
        if (Build.VERSION.SDK_INT >= 26) {
            val channel = NotificationChannel(CHANNEL, c.channelName, NotificationManager.IMPORTANCE_HIGH)
            manager.createNotificationChannel(channel)
        }
        val open = Intent(context, PyOutreachOpenActivity::class.java)
            // Unique per message, or Android would reuse an earlier intent.
            .setData(Uri.fromParts("pyoutreach", id, null))
            .putExtra("receipt", receipt)
            .putExtra("link", data["link"])
        val flags = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        val notification = NotificationCompat.Builder(context, CHANNEL)
            .setSmallIcon(c.icon)
            .setContentTitle(data["title"])
            .setContentText(data["body"])
            .setStyle(NotificationCompat.BigTextStyle().bigText(data["body"]))
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setAutoCancel(true)
            // A repeat makes no second sound.
            .setOnlyAlertOnce(true)
            .setContentIntent(PendingIntent.getActivity(context, 0, open, flags))
            .build()
        // Off for the app or for the channel: nothing is shown, so nothing is reported.
        val blocked = Build.VERSION.SDK_INT >= 26 &&
            manager.getNotificationChannel(CHANNEL)?.importance == NotificationManager.IMPORTANCE_NONE
        if (!manager.areNotificationsEnabled() || blocked) return true
        try {
            // The tag makes a repeat replace the first instead of showing twice.
            manager.notify(id, 0, notification)
        } catch (e: SecurityException) {
            return true
        }
        report(context, receipt, "displayed")
        return true
    }
}
