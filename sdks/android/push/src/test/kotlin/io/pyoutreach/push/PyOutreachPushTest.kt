package io.pyoutreach.push

import android.app.Application
import android.app.NotificationManager
import android.content.Intent
import com.google.firebase.messaging.RemoteMessage
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.io.IOException
import java.net.InetAddress
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [23, 34])
class PyOutreachPushTest {
    private data class Call(val method: String, val path: String, val auth: String?, val body: JSONObject)

    private val calls = CopyOnWriteArrayList<Call>()
    private var status = 204
    private lateinit var server: MockWebServer
    private val app: Application get() = RuntimeEnvironment.getApplication()
    private val notifications get() = shadowOf(app.getSystemService(NotificationManager::class.java))
    private val data = mapOf(
        "title" to "Hi", "body" to "There", "link" to "https://shop.example/cart", "message_id" to "m1", "receipt" to "r1",
    )

    @Before fun start() {
        server = MockWebServer()
        server.dispatcher = object : Dispatcher() {
            override fun dispatch(request: RecordedRequest): MockResponse {
                val body = JSONObject(request.body.readUtf8())
                calls += Call(request.method!!, request.path!!, request.getHeader("authorization"), body)
                return MockResponse().setResponseCode(status)
            }
        }
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        PyOutreachPush.configure("http://127.0.0.1:${server.port}/", android.R.drawable.ic_dialog_info) { "tok" }
    }

    @After fun stop() = server.shutdown()

    private fun receive(values: Map<String, String>) {
        val service = Robolectric.setupService(PyOutreachMessagingService::class.java)
        service.onMessageReceived(RemoteMessage.Builder("x").setData(values).build())
    }

    @Test fun registersTheDevice() {
        PyOutreachPush.device("PUT", "fcm-1")
        val call = calls.single()
        assertEquals(listOf("PUT", "/v1/client/device", "Bearer tok"), listOf(call.method, call.path, call.auth))
        assertEquals("android", call.body["platform"])
        assertEquals("fcm-1", call.body["token"])
        status = 401
        assertThrows(IOException::class.java) { PyOutreachPush.device("PUT", "fcm-1") }
    }

    @Test fun showsOnceAndReportsDisplayed() {
        receive(data)
        receive(data)
        assertEquals(1, notifications.size())
        assertEquals("Hi", shadowOf(notifications.allNotifications[0]).contentTitle)
        assertEquals("displayed", calls[0].body["kind"])
        assertEquals("r1", calls[0].body["receipt"])
    }

    // Robolectric's switch has no effect on the way Android 6 is asked.
    @Config(sdk = [34])
    @Test fun reportsNothingWhenNotificationsAreOff() {
        notifications.setNotificationsEnabled(false)
        receive(data)
        assertEquals(0, calls.size)
    }

    @Test fun leavesOtherPushesAloneAndSurvivesAnOutage() {
        receive(mapOf("title" to "other"))
        assertFalse(PyOutreachPush.handle(app, mapOf("title" to "other")))
        assertEquals(0, notifications.size())
        server.shutdown()
        receive(data)
        assertEquals(1, notifications.size())
    }

    @Test fun reportsWaitForAConnection() {
        status = 503
        receive(data)
        receive(data + mapOf("message_id" to "m2", "receipt" to "r2"))
        status = 204
        calls.clear()
        PyOutreachPush.flush(app)
        assertEquals(listOf("r1", "r2"), calls.map { it.body["receipt"] })
        calls.clear()
        PyOutreachPush.flush(app)
        assertEquals(0, calls.size)
    }

    private fun tap(link: String): Intent? {
        receive(data + ("link" to link))
        val intent = shadowOf(notifications.allNotifications.last().contentIntent).savedIntent
        shadowOf(app).checkActivities(true)
        Robolectric.buildActivity(PyOutreachOpenActivity::class.java, intent).create()
        PyOutreachPush.background.submit {}.get(10, TimeUnit.SECONDS)
        assertEquals("clicked", calls.last().body["kind"])
        return shadowOf(app).nextStartedActivity
    }

    @Test fun tapReportsTheClickAndOpensOnlySafeLinks() {
        val view = Intent(Intent.ACTION_VIEW, android.net.Uri.parse("https://shop.example/cart"))
        val browser = android.content.pm.ResolveInfo().apply {
            activityInfo = android.content.pm.ActivityInfo().apply { packageName = "browser"; name = "B" }
        }
        @Suppress("DEPRECATION")
        shadowOf(app.packageManager).addResolveInfoForIntent(view, browser)
        assertEquals("https://shop.example/cart", tap("https://shop.example/cart")?.dataString)
        assertNull(tap("tel:+15550100"))
    }
}
