package io.pyoutreach.push

import android.util.Log
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage

/** Firebase calls both methods on a background thread. */
open class PyOutreachMessagingService : FirebaseMessagingService() {
    override fun onMessageReceived(message: RemoteMessage) {
        PyOutreachPush.handle(this, message.data)
    }

    override fun onNewToken(token: String) {
        try {
            PyOutreachPush.device("PUT", token)
        } catch (e: Exception) {
            // Not signed in yet, or offline: register() at next launch covers it.
            Log.i(PyOutreachPush.TAG, "the new token was not registered yet: ${e.message}")
        }
    }
}
